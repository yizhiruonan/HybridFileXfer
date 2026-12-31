//! L0 pure multi-target send-job ledger.
//!
//! This is deliberately NOT wired into the picker, PilotSend, pending,
//! control or any window. It fixes the identities and aggregation contract
//! for a possible fan-out feature while r23 keeps its single-target
//! behaviour unchanged. No I/O, clocks, threads or global mutable state.
//! Only an already-authoritative send_terminal::Outcome::Verified can mark
//! a target (and therefore the whole job) verified. Queue/Taken facts never do.

use std::path::PathBuf;

use hfx_receiver::pending::{FanoutId, OwnedBatch, OwnedBatchState, OwnedFanout, OwnedTicket};
use hfx_receiver::send_terminal::Outcome;

pub const MAX_JOB_TARGETS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SendJobId(pub u64);

/// Opaque exact session key. Never parsed, normalised or rendered here.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionKey(String);

impl SessionKey {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Identity of one already-authoritative receipt observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiptRef {
    pub generation: u64,
    pub operation: u64,
    pub device: SessionKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueFact {
    Unbound,
    Queued(OwnedTicket),
    Offered(OwnedTicket),
    Taken(OwnedTicket),
    Withdrawn(OwnedTicket),
}

impl QueueFact {
    pub fn ticket(self) -> Option<OwnedTicket> {
        match self {
            Self::Unbound => None,
            Self::Queued(t) | Self::Offered(t) | Self::Taken(t) | Self::Withdrawn(t) => Some(t),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryFact {
    NotStarted,
    InFlight(ReceiptRef),
    Finished {
        receipt: ReceiptRef,
        outcome: Outcome,
    },
    Uncertain(UncertainReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UncertainReason {
    GenerationEnded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetAttempt {
    key: SessionKey,
    queue: QueueFact,
    delivery: DeliveryFact,
}

impl TargetAttempt {
    pub fn key(&self) -> &SessionKey {
        &self.key
    }

    pub fn queue(&self) -> QueueFact {
        self.queue
    }

    pub fn delivery(&self) -> &DeliveryFact {
        &self.delivery
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendJob {
    id: SendJobId,
    generation: u64,
    paths: Vec<PathBuf>,
    targets: Vec<TargetAttempt>,
    fanout_id: Option<FanoutId>,
    projection_warning: bool,
    generation_ended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobModelError {
    InvalidJobId,
    EmptyPaths,
    EmptyTargets,
    TooManyTargets,
    EmptyTarget { index: usize },
    DuplicateTarget { first: usize, index: usize },
    UnknownTarget,
    TicketAlreadyBound,
    TicketMismatch,
    FanoutAlreadyBound,
    FanoutMismatch,
    InvalidQueueTransition,
    GenerationMismatch,
    InvalidOperation,
    AlreadyInFlight,
    AlreadyFinished,
    NotInFlight,
    ReceiptConflict,
    AlreadyEnded,
    DuplicateStart,
}

impl SendJob {
    pub fn new(
        id: SendJobId,
        generation: u64,
        paths: Vec<PathBuf>,
        keys: &[SessionKey],
    ) -> Result<Self, JobModelError> {
        if id.0 == 0 {
            return Err(JobModelError::InvalidJobId);
        }
        if paths.is_empty() {
            return Err(JobModelError::EmptyPaths);
        }
        if keys.is_empty() {
            return Err(JobModelError::EmptyTargets);
        }
        if keys.len() > MAX_JOB_TARGETS {
            return Err(JobModelError::TooManyTargets);
        }
        let mut targets = Vec::with_capacity(keys.len());
        for (index, key) in keys.iter().enumerate() {
            if key.as_str().is_empty() {
                return Err(JobModelError::EmptyTarget { index });
            }
            if let Some(first) = keys[..index].iter().position(|prior| prior == key) {
                return Err(JobModelError::DuplicateTarget { first, index });
            }
            targets.push(TargetAttempt {
                key: key.clone(),
                queue: QueueFact::Unbound,
                delivery: DeliveryFact::NotStarted,
            });
        }
        Ok(Self {
            id,
            generation,
            paths,
            targets,
            fanout_id: None,
            projection_warning: false,
            generation_ended: false,
        })
    }

    pub fn id(&self) -> SendJobId {
        self.id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn targets(&self) -> &[TargetAttempt] {
        &self.targets
    }

    pub fn target(&self, key: &SessionKey) -> Option<&TargetAttempt> {
        self.targets.iter().find(|target| &target.key == key)
    }

    pub fn projection_warning(&self) -> bool {
        self.projection_warning
    }

    pub fn fanout_id(&self) -> Option<FanoutId> {
        self.fanout_id
    }

    /// Bind a real atomic L1 fan-out result in one step. The parent targets,
    /// exact order and each child's path snapshot must match this job; all
    /// children are bound through the same unique-ticket rules. Any mismatch
    /// leaves the ledger untouched. This only records queue facts: bindings
    /// are still never delivery/Verified evidence.
    pub fn bind_fanout(&mut self, fanout: &OwnedFanout) -> Result<(), JobModelError> {
        if self.fanout_id.is_some() {
            return Err(JobModelError::FanoutAlreadyBound);
        }
        if fanout.id.0 == 0 || fanout.targets.len() != self.targets.len() {
            return Err(JobModelError::FanoutMismatch);
        }
        let mut candidate = self.clone();
        for index in 0..candidate.targets.len() {
            let child = &fanout.targets[index];
            if child.target != candidate.targets[index].key.as_str()
                || child.paths != candidate.paths
            {
                return Err(JobModelError::FanoutMismatch);
            }
            let key = candidate.targets[index].key.clone();
            candidate.bind_ticket(&key, child.ticket)?;
        }
        candidate.fanout_id = Some(fanout.id);
        *self = candidate;
        Ok(())
    }

    fn target_index(&self, key: &SessionKey) -> Result<usize, JobModelError> {
        self.targets
            .iter()
            .position(|target| &target.key == key)
            .ok_or(JobModelError::UnknownTarget)
    }

    /// Bind a child ticket to exactly one target. A ticket can never belong to
    /// two targets and a second ticket can never replace the first binding.
    pub fn bind_ticket(
        &mut self,
        key: &SessionKey,
        ticket: OwnedTicket,
    ) -> Result<(), JobModelError> {
        let index = self.target_index(key)?;
        if self.targets[index].queue != QueueFact::Unbound {
            return Err(JobModelError::TicketMismatch);
        }
        if self
            .targets
            .iter()
            .any(|target| target.queue.ticket() == Some(ticket))
        {
            return Err(JobModelError::TicketAlreadyBound);
        }
        self.targets[index].queue = QueueFact::Queued(ticket);
        Ok(())
    }

    /// Apply a queue-only fact from pending. This never advances delivery.
    pub fn observe_queue(
        &mut self,
        key: &SessionKey,
        ticket: OwnedTicket,
        state: OwnedBatchState,
    ) -> Result<(), JobModelError> {
        let index = self.target_index(key)?;
        let current = self.targets[index].queue;
        if current.ticket() != Some(ticket) {
            return Err(JobModelError::TicketMismatch);
        }
        let next = match (current, state) {
            (QueueFact::Queued(_), OwnedBatchState::Queued) => current,
            (QueueFact::Queued(_), OwnedBatchState::Offered) => QueueFact::Offered(ticket),
            (QueueFact::Queued(_), OwnedBatchState::Taken) => QueueFact::Taken(ticket),
            (QueueFact::Queued(_), OwnedBatchState::Withdrawn) => QueueFact::Withdrawn(ticket),
            (QueueFact::Offered(_), OwnedBatchState::Offered) => current,
            (QueueFact::Offered(_), OwnedBatchState::Taken) => QueueFact::Taken(ticket),
            (QueueFact::Taken(_), OwnedBatchState::Taken) => current,
            (QueueFact::Withdrawn(_), OwnedBatchState::Withdrawn) => current,
            _ => return Err(JobModelError::InvalidQueueTransition),
        };
        self.targets[index].queue = next;
        Ok(())
    }

    fn validate_receipt(&self, receipt: &ReceiptRef) -> Result<usize, JobModelError> {
        if receipt.generation != self.generation {
            return Err(JobModelError::GenerationMismatch);
        }
        if receipt.operation == 0 {
            return Err(JobModelError::InvalidOperation);
        }
        self.target_index(&receipt.device)
    }

    pub fn observe_receipt_started(&mut self, receipt: ReceiptRef) -> Result<(), JobModelError> {
        let index = self.validate_receipt(&receipt)?;
        if self.generation_ended {
            return Err(JobModelError::AlreadyEnded);
        }
        match &self.targets[index].delivery {
            DeliveryFact::NotStarted => {
                self.targets[index].delivery = DeliveryFact::InFlight(receipt);
                Ok(())
            }
            DeliveryFact::InFlight(existing) if existing == &receipt => {
                Err(JobModelError::DuplicateStart)
            }
            DeliveryFact::InFlight(_) => Err(JobModelError::AlreadyInFlight),
            DeliveryFact::Finished { .. } => Err(JobModelError::AlreadyFinished),
            DeliveryFact::Uncertain(_) => Err(JobModelError::AlreadyEnded),
        }
    }

    pub fn observe_receipt_finished(
        &mut self,
        receipt: ReceiptRef,
        outcome: Outcome,
    ) -> Result<(), JobModelError> {
        let index = self.validate_receipt(&receipt)?;
        match &self.targets[index].delivery {
            DeliveryFact::InFlight(current) if current == &receipt => {
                self.targets[index].delivery = DeliveryFact::Finished { receipt, outcome };
                Ok(())
            }
            DeliveryFact::Finished {
                receipt: prior,
                outcome: prior_outcome,
            } if prior == &receipt && *prior_outcome == outcome => Ok(()),
            DeliveryFact::Finished { .. } => Err(JobModelError::ReceiptConflict),
            DeliveryFact::NotStarted | DeliveryFact::Uncertain(_) => {
                Err(JobModelError::NotInFlight)
            }
            DeliveryFact::InFlight(_) => Err(JobModelError::ReceiptConflict),
        }
    }

    /// A generation end is uncertain for targets without a real terminal
    /// outcome. Already authoritative Verified/Failure results are preserved.
    pub fn observe_generation_ended(&mut self, generation: u64) -> Result<usize, JobModelError> {
        if generation != self.generation {
            return Err(JobModelError::GenerationMismatch);
        }
        self.generation_ended = true;
        let mut changed = 0;
        for target in &mut self.targets {
            if !matches!(
                &target.delivery,
                DeliveryFact::Finished { .. } | DeliveryFact::Uncertain(_)
            ) {
                target.delivery = DeliveryFact::Uncertain(UncertainReason::GenerationEnded);
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Projection warnings are job-level and never terminalise a target.
    pub fn observe_projection_warning(&mut self, generation: u64) -> Result<(), JobModelError> {
        if generation != self.generation {
            return Err(JobModelError::GenerationMismatch);
        }
        self.projection_warning = true;
        Ok(())
    }

    pub fn summary(&self) -> JobSummary {
        let mut summary = JobSummary {
            total_targets: self.targets.len(),
            verified: 0,
            failed: 0,
            neutral_finished: 0,
            in_flight: 0,
            not_started: 0,
            uncertain: 0,
            projection_warning: self.projection_warning,
        };
        for target in &self.targets {
            match &target.delivery {
                DeliveryFact::NotStarted => summary.not_started += 1,
                DeliveryFact::InFlight(_) => summary.in_flight += 1,
                DeliveryFact::Uncertain(_) => summary.uncertain += 1,
                DeliveryFact::Finished { outcome, .. } => match outcome {
                    Outcome::Verified => summary.verified += 1,
                    Outcome::Interrupted | Outcome::Unconfirmed => summary.neutral_finished += 1,
                    Outcome::PeerRejected | Outcome::VerificationFailed | Outcome::LocalFailure => {
                        summary.failed += 1
                    }
                },
            }
        }
        summary
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobSummary {
    pub total_targets: usize,
    pub verified: usize,
    pub failed: usize,
    pub neutral_finished: usize,
    pub in_flight: usize,
    pub not_started: usize,
    pub uncertain: usize,
    pub projection_warning: bool,
}

impl JobSummary {
    pub fn all_verified(self) -> bool {
        self.total_targets > 0 && self.verified == self.total_targets
    }

    pub fn pending(self) -> usize {
        self.in_flight + self.not_started
    }

    pub fn is_terminal(self) -> bool {
        self.verified + self.failed + self.neutral_finished + self.uncertain == self.total_targets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> SessionKey {
        SessionKey::new(name)
    }

    fn job(keys: &[&str]) -> SendJob {
        let keys: Vec<SessionKey> = keys.iter().map(|name| key(name)).collect();
        SendJob::new(
            SendJobId(7),
            11,
            vec![PathBuf::from("synthetic-a.bin")],
            &keys,
        )
        .unwrap()
    }

    fn receipt(device: &str, operation: u64) -> ReceiptRef {
        ReceiptRef {
            generation: 11,
            operation,
            device: key(device),
        }
    }

    fn started(job: &mut SendJob, device: &str, operation: u64) {
        job.observe_receipt_started(receipt(device, operation))
            .unwrap();
    }

    fn finished(job: &mut SendJob, device: &str, operation: u64, outcome: Outcome) {
        job.observe_receipt_finished(receipt(device, operation), outcome)
            .unwrap();
    }

    #[test]
    fn only_verified_for_every_target_is_all_verified() {
        let mut j = job(&["dev-a", "dev-b", "dev-c"]);
        started(&mut j, "dev-a", 1);
        started(&mut j, "dev-b", 2);
        finished(&mut j, "dev-a", 1, Outcome::Verified);
        finished(&mut j, "dev-b", 2, Outcome::Verified);
        let s = j.summary();
        assert_eq!((s.verified, s.not_started), (2, 1));
        assert!(!s.all_verified() && !s.is_terminal());
        started(&mut j, "dev-c", 3);
        assert_eq!((j.summary().verified, j.summary().in_flight), (2, 1));
        assert!(!j.summary().all_verified());
        finished(&mut j, "dev-c", 3, Outcome::Verified);
        assert!(j.summary().all_verified() && j.summary().is_terminal());
    }

    #[test]
    fn each_non_verified_outcome_keeps_its_real_classification() {
        let mut j = job(&["a", "b", "c", "d", "e", "f"]);
        for (i, outcome) in [
            Outcome::Verified,
            Outcome::PeerRejected,
            Outcome::VerificationFailed,
            Outcome::LocalFailure,
            Outcome::Interrupted,
            Outcome::Unconfirmed,
        ]
        .into_iter()
        .enumerate()
        {
            let dev = ["a", "b", "c", "d", "e", "f"][i];
            started(&mut j, dev, i as u64 + 1);
            finished(&mut j, dev, i as u64 + 1, outcome);
        }
        let s = j.summary();
        assert_eq!(
            (s.verified, s.failed, s.neutral_finished, s.uncertain),
            (1, 3, 2, 0)
        );
        assert!(!s.all_verified() && s.is_terminal());
        assert!(matches!(
            j.target(&key("e")).unwrap().delivery(),
            DeliveryFact::Finished {
                outcome: Outcome::Interrupted,
                ..
            }
        ));
    }

    #[test]
    fn queue_facts_never_imply_delivery_or_success() {
        let mut j = job(&["a", "b"]);
        j.bind_ticket(&key("a"), OwnedTicket(1)).unwrap();
        j.observe_queue(&key("a"), OwnedTicket(1), OwnedBatchState::Offered)
            .unwrap();
        j.observe_queue(&key("a"), OwnedTicket(1), OwnedBatchState::Taken)
            .unwrap();
        assert_eq!(
            j.target(&key("a")).unwrap().queue(),
            QueueFact::Taken(OwnedTicket(1))
        );
        assert_eq!(
            j.target(&key("a")).unwrap().delivery(),
            &DeliveryFact::NotStarted
        );
        assert_eq!(j.summary().verified, 0);
        assert_eq!(j.target(&key("b")).unwrap().queue(), QueueFact::Unbound);
    }

    #[test]
    fn receipt_order_is_keyed_by_device_and_operation() {
        let mut j = job(&["a", "b"]);
        started(&mut j, "b", 20);
        started(&mut j, "a", 10);
        finished(&mut j, "b", 20, Outcome::Verified);
        finished(&mut j, "a", 10, Outcome::PeerRejected);
        assert!(matches!(
            j.target(&key("a")).unwrap().delivery(),
            DeliveryFact::Finished {
                outcome: Outcome::PeerRejected,
                ..
            }
        ));
        assert!(matches!(
            j.target(&key("b")).unwrap().delivery(),
            DeliveryFact::Finished {
                outcome: Outcome::Verified,
                ..
            }
        ));
    }

    #[test]
    fn wrong_operation_or_generation_or_device_is_rejected_without_mutation() {
        let mut j = job(&["a", "b"]);
        started(&mut j, "a", 1);
        let before = j.clone();
        assert_eq!(
            j.observe_receipt_finished(receipt("a", 2), Outcome::Verified),
            Err(JobModelError::ReceiptConflict)
        );
        assert_eq!(j.clone(), before);
        let mut other_gen = receipt("a", 1);
        other_gen.generation = 12;
        assert_eq!(
            j.observe_receipt_started(other_gen.clone()),
            Err(JobModelError::GenerationMismatch)
        );
        assert_eq!(
            j.observe_receipt_finished(other_gen, Outcome::Verified),
            Err(JobModelError::GenerationMismatch)
        );
        assert_eq!(j.clone(), before);
        assert_eq!(
            j.observe_receipt_started(receipt("unknown", 1)),
            Err(JobModelError::UnknownTarget)
        );
        let mut zero = receipt("b", 0);
        assert_eq!(
            j.observe_receipt_started(zero.clone()),
            Err(JobModelError::InvalidOperation)
        );
        zero.operation = 5;
        zero.device = key("a");
        assert_eq!(
            j.observe_receipt_started(zero),
            Err(JobModelError::AlreadyInFlight)
        );
        assert_eq!(j.clone(), before);
    }

    #[test]
    fn duplicate_started_is_rejected_and_does_not_replace_identity() {
        let mut j = job(&["a"]);
        started(&mut j, "a", 4);
        let before = j.clone();
        assert_eq!(
            j.observe_receipt_started(receipt("a", 4)),
            Err(JobModelError::DuplicateStart)
        );
        assert_eq!(
            j.observe_receipt_started(receipt("a", 5)),
            Err(JobModelError::AlreadyInFlight)
        );
        assert_eq!(j, before);
    }

    #[test]
    fn conflicting_or_late_finish_never_overwrites_terminal_or_verifies() {
        let mut j = job(&["a"]);
        finished_unstarted_is_rejected();
        started(&mut j, "a", 4);
        finished(&mut j, "a", 4, Outcome::PeerRejected);
        let before = j.clone();
        assert_eq!(
            j.observe_receipt_finished(receipt("a", 4), Outcome::Verified),
            Err(JobModelError::ReceiptConflict)
        );
        assert_eq!(
            j.observe_receipt_finished(receipt("a", 4), Outcome::LocalFailure),
            Err(JobModelError::ReceiptConflict)
        );
        assert_eq!(
            j.observe_receipt_started(receipt("a", 4)),
            Err(JobModelError::AlreadyFinished)
        );
        assert_eq!(j.clone(), before);
        assert_eq!(j.summary().verified, 0);
    }

    fn finished_unstarted_is_rejected() {
        let mut j = job(&["a"]);
        assert_eq!(
            j.observe_receipt_finished(receipt("a", 1), Outcome::Verified),
            Err(JobModelError::NotInFlight)
        );
        assert_eq!(j.summary().verified, 0);
    }

    #[test]
    fn identical_finished_retry_is_idempotent_but_changed_outcome_conflicts() {
        let mut j = job(&["a"]);
        started(&mut j, "a", 1);
        finished(&mut j, "a", 1, Outcome::Verified);
        let before = j.clone();
        j.observe_receipt_finished(receipt("a", 1), Outcome::Verified)
            .unwrap();
        assert_eq!(j, before);
        assert_eq!(
            j.observe_receipt_finished(receipt("a", 1), Outcome::Unconfirmed),
            Err(JobModelError::ReceiptConflict)
        );
        assert_eq!(j, before);
    }

    #[test]
    fn ticket_binding_is_exact_unique_and_one_way() {
        let mut j = job(&["a", "b"]);
        j.bind_ticket(&key("a"), OwnedTicket(3)).unwrap();
        assert_eq!(
            j.bind_ticket(&key("b"), OwnedTicket(3)),
            Err(JobModelError::TicketAlreadyBound)
        );
        assert_eq!(
            j.bind_ticket(&key("a"), OwnedTicket(4)),
            Err(JobModelError::TicketMismatch)
        );
        assert_eq!(
            j.bind_ticket(&key("missing"), OwnedTicket(5)),
            Err(JobModelError::UnknownTarget)
        );
        j.bind_ticket(&key("b"), OwnedTicket(4)).unwrap();
        assert_eq!(
            j.target(&key("a")).unwrap().queue().ticket(),
            Some(OwnedTicket(3))
        );
        assert_eq!(
            j.target(&key("b")).unwrap().queue().ticket(),
            Some(OwnedTicket(4))
        );
        assert_eq!(
            j.observe_queue(&key("a"), OwnedTicket(4), OwnedBatchState::Taken),
            Err(JobModelError::TicketMismatch)
        );
    }

    #[test]
    fn queue_transitions_are_monotonic_and_terminal_facts_stay_fixed() {
        let mut j = job(&["a"]);
        let t = OwnedTicket(9);
        j.bind_ticket(&key("a"), t).unwrap();
        j.observe_queue(&key("a"), t, OwnedBatchState::Offered)
            .unwrap();
        assert_eq!(
            j.observe_queue(&key("a"), t, OwnedBatchState::Queued),
            Err(JobModelError::InvalidQueueTransition)
        );
        assert_eq!(
            j.observe_queue(&key("a"), t, OwnedBatchState::Withdrawn),
            Err(JobModelError::InvalidQueueTransition)
        );
        j.observe_queue(&key("a"), t, OwnedBatchState::Taken)
            .unwrap();
        assert_eq!(
            j.observe_queue(&key("a"), t, OwnedBatchState::Offered),
            Err(JobModelError::InvalidQueueTransition)
        );
        j.observe_queue(&key("a"), t, OwnedBatchState::Taken)
            .unwrap();
        let mut w = job(&["a"]);
        w.bind_ticket(&key("a"), t).unwrap();
        w.observe_queue(&key("a"), t, OwnedBatchState::Withdrawn)
            .unwrap();
        assert_eq!(
            w.observe_queue(&key("a"), t, OwnedBatchState::Taken),
            Err(JobModelError::InvalidQueueTransition)
        );
    }

    #[test]
    fn generation_end_is_neutral_for_unfinished_and_preserves_real_terminal_results() {
        let mut j = job(&["done", "failed", "inflight", "queued"]);
        started(&mut j, "done", 1);
        finished(&mut j, "done", 1, Outcome::Verified);
        started(&mut j, "failed", 2);
        finished(&mut j, "failed", 2, Outcome::LocalFailure);
        started(&mut j, "inflight", 3);
        j.bind_ticket(&key("queued"), OwnedTicket(20)).unwrap();
        let before = j.clone();
        assert_eq!(
            j.observe_generation_ended(99),
            Err(JobModelError::GenerationMismatch)
        );
        assert_eq!(j, before);
        assert_eq!(j.observe_generation_ended(11), Ok(2));
        assert!(matches!(
            j.target(&key("done")).unwrap().delivery(),
            DeliveryFact::Finished {
                outcome: Outcome::Verified,
                ..
            }
        ));
        assert!(matches!(
            j.target(&key("failed")).unwrap().delivery(),
            DeliveryFact::Finished {
                outcome: Outcome::LocalFailure,
                ..
            }
        ));
        for dev in ["inflight", "queued"] {
            assert_eq!(
                j.target(&key(dev)).unwrap().delivery(),
                &DeliveryFact::Uncertain(UncertainReason::GenerationEnded)
            );
        }
        let s = j.summary();
        assert_eq!((s.verified, s.failed, s.uncertain), (1, 1, 2));
        assert!(!s.all_verified() && s.is_terminal());
        assert_eq!(
            j.observe_receipt_started(receipt("queued", 8)),
            Err(JobModelError::AlreadyEnded)
        );
        assert_eq!(
            j.observe_receipt_finished(receipt("queued", 8), Outcome::Verified),
            Err(JobModelError::NotInFlight)
        );
    }

    #[test]
    fn projection_warning_is_job_level_and_never_success_or_terminal() {
        let mut j = job(&["a", "b"]);
        started(&mut j, "a", 1);
        let before = j.clone();
        assert_eq!(
            j.observe_projection_warning(99),
            Err(JobModelError::GenerationMismatch)
        );
        assert_eq!(j, before);
        j.observe_projection_warning(11).unwrap();
        assert!(j.projection_warning());
        assert!(j.summary().projection_warning);
        assert_eq!(
            (
                j.summary().verified,
                j.summary().in_flight,
                j.summary().not_started
            ),
            (0, 1, 1)
        );
        assert!(!j.summary().all_verified() && !j.summary().is_terminal());
        assert!(matches!(
            j.target(&key("a")).unwrap().delivery(),
            DeliveryFact::InFlight(_)
        ));
        finished(&mut j, "a", 1, Outcome::Verified);
        assert!(
            j.projection_warning(),
            "warning remains disclosed while real outcomes still update"
        );
        assert_eq!(j.summary().verified, 1);
    }

    #[test]
    fn invalid_construction_is_atomic_and_rejects_empty_or_duplicate_targets() {
        let p = vec![PathBuf::from("synthetic.bin")];
        assert_eq!(
            SendJob::new(SendJobId(0), 1, p.clone(), &[key("a")]),
            Err(JobModelError::InvalidJobId)
        );
        assert_eq!(
            SendJob::new(SendJobId(1), 1, vec![], &[key("a")]),
            Err(JobModelError::EmptyPaths)
        );
        assert_eq!(
            SendJob::new(SendJobId(1), 1, p.clone(), &[]),
            Err(JobModelError::EmptyTargets)
        );
        assert_eq!(
            SendJob::new(SendJobId(1), 1, p.clone(), &[key("a"), key("")]),
            Err(JobModelError::EmptyTarget { index: 1 })
        );
        assert_eq!(
            SendJob::new(SendJobId(1), 1, p.clone(), &[key("a"), key("b"), key("a")]),
            Err(JobModelError::DuplicateTarget { first: 0, index: 2 })
        );
        let too_many: Vec<SessionKey> = (0..=MAX_JOB_TARGETS)
            .map(|i| key(&format!("dev-{i}")))
            .collect();
        assert_eq!(
            SendJob::new(SendJobId(1), 1, p, &too_many),
            Err(JobModelError::TooManyTargets)
        );
    }

    #[test]
    fn external_receipts_are_not_attributed_to_any_existing_job() {
        let mut j = job(&["a", "b"]);
        started(&mut j, "a", 1);
        let before = j.clone();
        let external = receipt("a", 99);
        assert_eq!(
            j.observe_receipt_finished(external, Outcome::Verified),
            Err(JobModelError::ReceiptConflict)
        );
        assert_eq!(j.clone(), before);
        assert_eq!(j.summary().verified, 0);
    }

    fn synthetic_fanout(paths: &[PathBuf], keys: &[&str], first_ticket: u64) -> OwnedFanout {
        OwnedFanout {
            id: FanoutId(31),
            targets: keys
                .iter()
                .enumerate()
                .map(|(index, target)| OwnedBatch {
                    ticket: OwnedTicket(first_ticket + index as u64),
                    target: (*target).to_owned(),
                    paths: paths.to_vec(),
                })
                .collect(),
        }
    }

    #[test]
    fn binding_real_shape_fanout_assigns_only_queue_facts_and_is_one_way() {
        let mut j = job(&["a", "b"]);
        let paths = j.paths().to_vec();
        let fanout = synthetic_fanout(&paths, &["a", "b"], 10);
        j.bind_fanout(&fanout).unwrap();
        assert_eq!(j.fanout_id(), Some(FanoutId(31)));
        for (target, ticket) in j.targets().iter().zip([OwnedTicket(10), OwnedTicket(11)]) {
            assert_eq!(target.queue(), QueueFact::Queued(ticket));
            assert_eq!(target.delivery(), &DeliveryFact::NotStarted);
        }
        let s = j.summary();
        assert_eq!(
            (s.verified, s.failed, s.in_flight, s.not_started),
            (0, 0, 0, 2)
        );
        assert!(!s.all_verified());
        let before = j.clone();
        assert_eq!(
            j.bind_fanout(&fanout),
            Err(JobModelError::FanoutAlreadyBound)
        );
        assert_eq!(j, before);
        assert_eq!(
            j.observe_receipt_finished(receipt("a", 5), Outcome::Verified),
            Err(JobModelError::NotInFlight)
        );
    }

    #[test]
    fn mismatched_or_duplicate_fanout_binding_is_atomic() {
        let mut j = job(&["a", "b"]);
        let paths = j.paths().to_vec();
        let original = j.clone();
        let wrong_len = synthetic_fanout(&paths, &["a"], 10);
        assert_eq!(
            j.bind_fanout(&wrong_len),
            Err(JobModelError::FanoutMismatch)
        );
        assert_eq!(j, original);
        let wrong_order = synthetic_fanout(&paths, &["b", "a"], 10);
        assert_eq!(
            j.bind_fanout(&wrong_order),
            Err(JobModelError::FanoutMismatch)
        );
        assert_eq!(j, original);
        let mut wrong_paths = synthetic_fanout(&paths, &["a", "b"], 10);
        wrong_paths.targets[1].paths = vec![PathBuf::from("other-snapshot.bin")];
        assert_eq!(
            j.bind_fanout(&wrong_paths),
            Err(JobModelError::FanoutMismatch)
        );
        assert_eq!(j, original);
        let mut duplicate_ticket = synthetic_fanout(&paths, &["a", "b"], 10);
        duplicate_ticket.targets[1].ticket = OwnedTicket(10);
        assert_eq!(
            j.bind_fanout(&duplicate_ticket),
            Err(JobModelError::TicketAlreadyBound)
        );
        assert_eq!(j, original);
        let mut zero_parent = synthetic_fanout(&paths, &["a", "b"], 10);
        zero_parent.id = FanoutId(0);
        assert_eq!(
            j.bind_fanout(&zero_parent),
            Err(JobModelError::FanoutMismatch)
        );
        assert_eq!(j, original);
        j.bind_fanout(&synthetic_fanout(&paths, &["a", "b"], 10))
            .unwrap();
        assert_eq!(
            j.target(&key("a")).unwrap().queue(),
            QueueFact::Queued(OwnedTicket(10))
        );
        assert_eq!(
            j.target(&key("b")).unwrap().queue(),
            QueueFact::Queued(OwnedTicket(11))
        );
    }
}
