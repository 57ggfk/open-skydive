use crate::{
    frame::FrameService,
    platform::{ActionOperation, InputInjector, SignedAction},
    repeat::{RepeatConfig, RepeatGuard, RepeatSample},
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
    repeat: RepeatGuard,
}
#[derive(Clone)]
pub struct ActionQueue {
    inner: Arc<Mutex<QueueState>>,
    gate: Gate,
}
impl ActionQueue {
    pub fn new(gate: Gate) -> Self {
        Self::with_repeat_config(gate, RepeatConfig::default())
    }
    /// Build a queue whose repeat guard uses an explicit configuration.
    pub fn with_repeat_config(gate: Gate, repeat: RepeatConfig) -> Self {
        Self {
            inner: Arc::new(Mutex::new(QueueState {
                repeat: RepeatGuard::new(repeat),
                ..QueueState::default()
            })),
            gate,
        }
    }
    /// The repeat-guard configuration this queue enforces.
    pub fn repeat_config(&self) -> RepeatConfig {
        self.inner
            .lock()
            .map(|s| s.repeat.config())
            .unwrap_or_default()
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
        // A stop always wins over the repeat guard: once a human has taken control the
        // action is aborted as a takeover, never reported as a repeat.
        let stopped = self.gate.taken_over();
        let repeated = if stopped {
            None
        } else {
            s.repeat
                .record(
                    repeat_sample(&request.operation, frames, ctx.now_mono_ms),
                    ctx.now_mono_ms,
                )
                .err()
                .map(|e| e.code)
        };
        if !stopped && repeated.is_none() {
            transition(
                &mut s,
                &mut record,
                ActionState::Gated,
                None,
                &ctx,
                &self.gate,
            );
        }
        let failure = if stopped {
            Some((ActionState::Aborted, ErrorCode::TakenOver))
        } else if let Some(code) = repeated {
            // Refused, recorded and queryable: never a silent drop and never a success.
            Some((ActionState::Denied, code))
        } else if !self.gate.drive_enabled() {
            Some((ActionState::Denied, ErrorCode::DryRun))
        } else if !ctx.human_confirmed && !self.gate.agent_session() {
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
                    // A stop that arrived while the target was being re-checked owns
                    // the screen now: nothing is injected and the record is aborted.
                    if self.gate.taken_over() {
                        transition(
                            &mut s,
                            &mut record,
                            ActionState::Aborted,
                            Some(ErrorCode::TakenOver),
                            &ctx,
                            &self.gate,
                        );
                    } else if let Some(injector) = injector {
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
                        let signed_epoch = signed.epoch;
                        // The gate may move between signing and the injection decision.
                        if self.gate.taken_over() || self.gate.epoch() != signed_epoch {
                            transition(
                                &mut s,
                                &mut record,
                                ActionState::Aborted,
                                Some(ErrorCode::TakenOver),
                                &ctx,
                                &self.gate,
                            );
                        } else {
                            transition(
                                &mut s,
                                &mut record,
                                ActionState::Executing,
                                None,
                                &ctx,
                                &self.gate,
                            );
                            let outcome = injector.inject(&signed, ctx.now_mono_ms);
                            // A pause or a termination during the injection always wins:
                            // the record is ABORTED, never DONE and never a plain failure.
                            if self.gate.taken_over() || self.gate.epoch() != signed_epoch {
                                transition(
                                    &mut s,
                                    &mut record,
                                    ActionState::Aborted,
                                    Some(ErrorCode::TakenOver),
                                    &ctx,
                                    &self.gate,
                                );
                            } else {
                                match outcome {
                                    Ok(out) if out.delivered => {
                                        transition(
                                            &mut s,
                                            &mut record,
                                            ActionState::Verifying,
                                            None,
                                            &ctx,
                                            &self.gate,
                                        );
                                        // The last word belongs to the human: a stop that
                                        // lands while verifying is not a completed action.
                                        if self.gate.taken_over()
                                            || self.gate.epoch() != signed_epoch
                                        {
                                            transition(
                                                &mut s,
                                                &mut record,
                                                ActionState::Aborted,
                                                Some(ErrorCode::TakenOver),
                                                &ctx,
                                                &self.gate,
                                            );
                                        } else {
                                            transition(
                                                &mut s,
                                                &mut record,
                                                ActionState::Done,
                                                None,
                                                &ctx,
                                                &self.gate,
                                            );
                                        }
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
/// Reduce an operation to what the repeat guard compares.
///
/// A click is compared by the screen point it resolves to, so the same point seen
/// through frames of different output size is one streak. A click whose target
/// cannot be resolved is refused later anyway; it is recorded as unmeasured, so it
/// still counts towards the streak instead of escaping the guard.
fn repeat_sample(
    operation: &ActionOperation,
    frames: &FrameService,
    now_mono_ms: u64,
) -> RepeatSample {
    match operation {
        ActionOperation::Click { target } => {
            let resolved = frames.resolve(target, now_mono_ms).ok();
            RepeatSample::for_click(target, resolved.as_ref())
        }
        _ => RepeatSample::from_operation(operation),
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
    fn repeat_threshold_blocks_before_the_injector_and_is_audited() {
        let (gate, _, injector) = setup();
        let threshold = crate::repeat::RepeatConfig::default().threshold();
        let queue = ActionQueue::new(gate);
        let mut records = Vec::new();
        for n in 0..threshold {
            let mut req = request();
            req.id = format!("repeat-{n}");
            req.idempotency_key = format!("repeat-key-{n}");
            let mut ctx = context();
            ctx.now_mono_ms += u64::from(n);
            records.push(
                queue
                    .execute(req, &FrameService::default(), ctx, Some(&injector))
                    .unwrap(),
            );
        }
        let blocked = records.last().unwrap();
        assert_eq!(blocked.status, ActionState::Denied);
        assert_eq!(blocked.error_code.as_deref(), Some("E_REPEAT_BLOCKED"));
        assert_eq!(injector.0.load(Ordering::SeqCst), threshold as usize - 1);
        assert!(queue.audit().iter().any(|entry| {
            entry.action_id == blocked.id && entry.outcome.as_deref() == Some("E_REPEAT_BLOCKED")
        }));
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

    /// An injector that trips the gate from inside the injection, which is the only
    /// moment a stop can land while an action is executing.
    struct TrippingInjector {
        calls: AtomicUsize,
        gate: Gate,
        terminate: bool,
    }
    impl InputInjector for TrippingInjector {
        fn inject(&self, _: &SignedAction, _: u64) -> Result<InjectResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.terminate {
                self.gate.terminate_at("double_escape", 5);
            } else {
                self.gate
                    .on_input_at(InputOrigin::Human, "physical_input", 5);
            }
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

    fn setup_with_floor() -> (Gate, ActionQueue, CountingInjector) {
        let gate = Gate::new();
        gate.approve_drive_from_overlay(InputOrigin::Human, true)
            .unwrap();
        let q = ActionQueue::with_repeat_config(
            gate.clone(),
            RepeatConfig::new(Some(crate::repeat::MIN_THRESHOLD)).unwrap(),
        );
        (gate, q, CountingInjector(AtomicUsize::new(0)))
    }

    fn typed(id: &str, key: &str, text: &str) -> ActionRequest {
        ActionRequest {
            id: id.into(),
            idempotency_key: key.into(),
            operation: ActionOperation::Type { text: text.into() },
            base_seq: None,
            snapshot_epoch: None,
            semantic_role: None,
            semantic_name: None,
            requires_confirm: true,
        }
    }

    fn keyed(id: &str, key: &str, keys: &[&str]) -> ActionRequest {
        ActionRequest {
            id: id.into(),
            idempotency_key: key.into(),
            operation: ActionOperation::Key {
                keys: keys.iter().map(|k| (*k).to_owned()).collect(),
            },
            base_seq: None,
            snapshot_epoch: None,
            semantic_role: None,
            semantic_name: None,
            requires_confirm: true,
        }
    }

    fn click(id: &str, key: &str, target: crate::types::FrameTarget) -> ActionRequest {
        ActionRequest {
            id: id.into(),
            idempotency_key: key.into(),
            operation: ActionOperation::Click { target },
            base_seq: None,
            snapshot_epoch: None,
            semantic_role: None,
            semantic_name: None,
            requires_confirm: true,
        }
    }

    fn run(
        q: &ActionQueue,
        req: ActionRequest,
        frames: &FrameService,
        at: u64,
        injector: &dyn InputInjector,
    ) -> ActionRecord {
        let mut ctx = context();
        ctx.now_mono_ms = at;
        q.execute(req, frames, ctx, Some(injector)).unwrap()
    }

    /// A human who already took control owns the answer: the same action repeated
    /// past the threshold is still a takeover, never a repeat verdict.
    #[test]
    fn a_stop_wins_over_the_repeat_guard() {
        let (gate, q, i) = setup();
        gate.set_pause_on_human_input(true);
        gate.on_input_at(InputOrigin::Human, "physical_input", 1);
        let frames = FrameService::default();
        let threshold = RepeatConfig::default().threshold();
        for n in 0..=threshold {
            let record = run(
                &q,
                typed(&format!("stop-{n}"), &format!("stop-key-{n}"), "same"),
                &frames,
                100 + u64::from(n),
                &i,
            );
            assert_eq!(record.status, ActionState::Aborted, "attempt {n}");
            assert_eq!(record.error_code.as_deref(), Some("E_TAKEN_OVER"));
        }
        assert_eq!(i.0.load(Ordering::SeqCst), 0);
        assert!(
            !q.audit()
                .iter()
                .any(|e| e.outcome.as_deref() == Some("E_REPEAT_BLOCKED")),
            "a stop must never be reported as a blocked repeat"
        );
    }

    /// Actions refused by a stop are not repetitions, so they must not shorten the
    /// streak of the same action once driving resumes.
    #[test]
    fn a_stopped_session_does_not_feed_the_repeat_streak() {
        let (gate, q, i) = setup_with_floor();
        let frames = FrameService::default();
        gate.set_pause_on_human_input(true);
        gate.on_input_at(InputOrigin::Human, "physical_input", 1);
        for n in 0..5 {
            assert_eq!(
                run(
                    &q,
                    typed(&format!("paused-{n}"), &format!("paused-key-{n}"), "same"),
                    &frames,
                    100 + n,
                    &i
                )
                .status,
                ActionState::Aborted
            );
        }
        gate.approve_drive_from_overlay(InputOrigin::Human, true)
            .unwrap();
        assert_eq!(
            run(&q, typed("live-0", "live-key-0", "same"), &frames, 200, &i).status,
            ActionState::Done,
            "the streak starts again after a stop; stopped attempts were never repetitions"
        );
        assert_eq!(
            run(&q, typed("live-1", "live-key-1", "same"), &frames, 201, &i).status,
            ActionState::Done
        );
        let blocked = run(&q, typed("live-2", "live-key-2", "same"), &frames, 202, &i);
        assert_eq!(blocked.status, ActionState::Denied);
        assert_eq!(blocked.error_code.as_deref(), Some("E_REPEAT_BLOCKED"));
    }

    /// A replay of an already accepted action returns the stored outcome and is not a
    /// new repetition.
    #[test]
    fn an_idempotent_replay_does_not_feed_the_repeat_streak() {
        let (_, q, i) = setup_with_floor();
        let frames = FrameService::default();
        let first = typed("idem-0", "idem-key-0", "same");
        assert_eq!(
            run(&q, first.clone(), &frames, 100, &i).status,
            ActionState::Done
        );
        let replay = run(&q, first, &frames, 101, &i);
        assert_eq!(replay.status, ActionState::Done);
        assert_eq!(replay.error_code, None);
        assert_eq!(
            run(&q, typed("idem-1", "idem-key-1", "same"), &frames, 102, &i).status,
            ActionState::Done,
            "a replay must not count, so the next real attempt is only the second"
        );
        let blocked = run(&q, typed("idem-2", "idem-key-2", "same"), &frames, 103, &i);
        assert_eq!(blocked.status, ActionState::Denied);
        assert_eq!(blocked.error_code.as_deref(), Some("E_REPEAT_BLOCKED"));
        assert_eq!(i.0.load(Ordering::SeqCst), 2);
    }

    /// The streak is strictly consecutive: one interleaved action restarts it.
    #[test]
    fn a_different_action_resets_the_streak_in_the_queue() {
        let (_, q, i) = setup_with_floor();
        let frames = FrameService::default();
        assert_eq!(
            run(&q, keyed("k-0", "kk-0", &["Enter"]), &frames, 100, &i).status,
            ActionState::Done
        );
        assert_eq!(
            run(&q, keyed("k-1", "kk-1", &["Enter"]), &frames, 101, &i).status,
            ActionState::Done
        );
        assert_eq!(
            run(&q, keyed("k-2", "kk-2", &["Escape"]), &frames, 102, &i).status,
            ActionState::Done
        );
        assert_eq!(
            run(&q, keyed("k-3", "kk-3", &["Enter"]), &frames, 103, &i).status,
            ActionState::Done,
            "a per-kind counter would block this fourth Enter"
        );
        assert_eq!(
            run(&q, keyed("k-4", "kk-4", &["Enter"]), &frames, 104, &i).status,
            ActionState::Done
        );
        let blocked = run(&q, keyed("k-5", "kk-5", &["Enter"]), &frames, 105, &i);
        assert_eq!(blocked.status, ActionState::Denied);
        assert_eq!(blocked.error_code.as_deref(), Some("E_REPEAT_BLOCKED"));
    }

    /// The same screen point seen through two frames of different output size is one
    /// streak. Frame pixels alone would call these two different clicks.
    #[test]
    fn the_same_screen_point_across_frame_sizes_is_one_streak() {
        use crate::frame::{EncodeSpec, RawFrame};
        use crate::types::{CoordSpace, FrameTarget};

        let (_, q, i) = setup_with_floor();
        let mut frames = FrameService::default();
        let raw = RawFrame {
            width: 400,
            height: 400,
            rgba: vec![7; 400 * 400 * 4],
            display_id: "primary".into(),
            dpi_scale: 1.0,
            origin_x: 0.0,
            origin_y: 0.0,
        };
        let full = frames
            .ingest(
                raw.clone(),
                EncodeSpec {
                    max_width: 400,
                    ..EncodeSpec::default()
                },
                0,
                false,
            )
            .unwrap()
            .expect("the first frame is published");
        let half = frames
            .ingest(
                raw,
                EncodeSpec {
                    max_width: 200,
                    ..EncodeSpec::default()
                },
                10,
                true,
            )
            .unwrap()
            .expect("the second frame is published");
        assert!((full.scale - 1.0).abs() < 1e-9);
        assert!((half.scale - 2.0).abs() < 1e-9);

        // Both targets land on the same logical point, 200,200.
        let in_full = FrameTarget {
            space: CoordSpace::FramePx,
            frame_id: full.id.clone(),
            base_seq: full.seq,
            x: 200.0,
            y: 200.0,
            display_id: "primary".into(),
            dpi_scale: 1.0,
        };
        let in_half = FrameTarget {
            space: CoordSpace::FramePx,
            frame_id: half.id.clone(),
            base_seq: half.seq,
            x: 100.0,
            y: 100.0,
            display_id: "primary".into(),
            dpi_scale: 1.0,
        };
        assert_eq!(
            frames.resolve(&in_full, 100).unwrap().x,
            frames.resolve(&in_half, 100).unwrap().x
        );

        assert_eq!(
            run(&q, click("c-0", "ck-0", in_full.clone()), &frames, 100, &i).status,
            ActionState::Done
        );
        assert_eq!(
            run(&q, click("c-1", "ck-1", in_half), &frames, 101, &i).status,
            ActionState::Done
        );
        let blocked = run(&q, click("c-2", "ck-2", in_full), &frames, 102, &i);
        assert_eq!(
            blocked.status,
            ActionState::Denied,
            "frame pixels 200 and 100 are the same screen point"
        );
        assert_eq!(blocked.error_code.as_deref(), Some("E_REPEAT_BLOCKED"));
        assert_eq!(i.0.load(Ordering::SeqCst), 2);
    }

    /// A pause that lands while the action is executing must abort it: the record is
    /// ABORTED with the takeover code and no DONE entry is ever audited.
    #[test]
    fn a_pause_during_execution_aborts_and_never_reports_done() {
        let gate = Gate::new();
        gate.approve_drive_from_overlay(InputOrigin::Human, true)
            .unwrap();
        gate.set_pause_on_human_input(true);
        let q = ActionQueue::new(gate.clone());
        let injector = TrippingInjector {
            calls: AtomicUsize::new(0),
            gate: gate.clone(),
            terminate: false,
        };
        let record = run(
            &q,
            typed("exec-pause", "exec-pause-key", "same"),
            &FrameService::default(),
            100,
            &injector,
        );
        assert_eq!(injector.calls.load(Ordering::SeqCst), 1);
        assert_eq!(record.status, ActionState::Aborted);
        assert_eq!(record.error_code.as_deref(), Some("E_TAKEN_OVER"));
        assert_eq!(q.status("exec-pause").unwrap().status, ActionState::Aborted);
        assert!(
            !q.audit()
                .iter()
                .any(|e| e.action_id == "exec-pause" && e.state == ActionState::Done),
            "a paused action must leave no DONE entry"
        );
        assert!(q.audit().iter().any(|e| e.action_id == "exec-pause"
            && e.state == ActionState::Aborted
            && e.outcome.as_deref() == Some("E_TAKEN_OVER")));
        assert_eq!(gate.status().state, "PAUSED");
    }

    /// A termination that lands while the action is executing is equally final.
    #[test]
    fn stop_during_executing_action_yields_aborted() {
        let gate = Gate::new();
        gate.approve_drive_from_overlay(InputOrigin::Human, true)
            .unwrap();
        gate.set_pause_on_human_input(true);
        let q = ActionQueue::new(gate.clone());
        let injector = TrippingInjector {
            calls: AtomicUsize::new(0),
            gate: gate.clone(),
            terminate: false,
        };
        let record = run(
            &q,
            typed("spec-stop-exec", "spec-stop-exec-key", "same"),
            &FrameService::default(),
            100,
            &injector,
        );
        assert_eq!(
            injector.calls.load(Ordering::SeqCst),
            1,
            "the stop arrives after execution began"
        );
        assert_eq!(record.status, ActionState::Aborted);
        assert_eq!(record.error_code.as_deref(), Some("E_TAKEN_OVER"));
        assert!(
            !q.audit()
                .iter()
                .any(|entry| entry.action_id == record.id && entry.state == ActionState::Done)
        );
        assert!(
            q.audit()
                .iter()
                .any(|entry| entry.action_id == record.id && entry.state == ActionState::Aborted)
        );
    }

    #[test]
    fn a_termination_during_execution_aborts_and_never_reports_done() {
        let gate = Gate::new();
        gate.approve_drive_from_overlay(InputOrigin::Human, true)
            .unwrap();
        let q = ActionQueue::new(gate.clone());
        let injector = TrippingInjector {
            calls: AtomicUsize::new(0),
            gate: gate.clone(),
            terminate: true,
        };
        let record = run(
            &q,
            typed("exec-stop", "exec-stop-key", "same"),
            &FrameService::default(),
            100,
            &injector,
        );
        assert_eq!(injector.calls.load(Ordering::SeqCst), 1);
        assert_eq!(record.status, ActionState::Aborted);
        assert_eq!(record.error_code.as_deref(), Some("E_TAKEN_OVER"));
        assert!(
            !q.audit()
                .iter()
                .any(|e| e.action_id == "exec-stop" && e.state == ActionState::Done),
            "a terminated action must leave no DONE entry"
        );
        let status = gate.status();
        assert_eq!(status.state, "TERMINATED");
        assert!(!status.resumable);
    }
}
