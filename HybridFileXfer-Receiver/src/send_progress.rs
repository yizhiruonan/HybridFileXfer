//! Additive per-round send telemetry for the CPUI trial (cpui-pilot only).
//!
//! This is deliberately independent of the legacy process-global
//! receiver::PROGRESS / SEND_TARGET state. One bounded channel belongs to one
//! real engine generation (the generation is bound by channel()); a real
//! computer-to-phone send round obtains a monotonic round id from its
//! send_terminal Receipt operation and publishes only cumulative payload bytes
//! that send_task actually wrote and flushed to the local transfer socket.
//!
//! Nothing here is delivery proof. Written socket bytes are not phone disk
//! contents or a verified digest; a full raw byte count is never success. The
//! only authoritative terminal results remain send_terminal receipts projected
//! by the CPUI send-receipt outbox. RoundGuard::drop emits only a neutral
//! Stopped event, which means telemetry for that round ended, never success or
//! failure.
//!
//! Bounded, non-blocking publication
//! ----------------------------------
//! * Publisher is a weak handle; Subscription exclusively owns the channel.
//! * Every producer path uses try_lock only. Full queue, lock contention or
//!   exhausted sequence counters drop the new event and conservatively set
//!   Batch::loss; older events are never overwritten. Progress samples are
//!   cumulative, so a later successfully enqueued sample still contains all
//!   real written bytes accumulated in the round state.
//! * RoundGuard is the single primary owner of a round. Its Drop disables
//!   further updates and enqueues Stopped while serialized with reporters, so
//!   no Progress can appear after Stopped. RoundReporter clones are cheap,
//!   Send + Sync and safe to move into send worker threads.
//! * No files, network, threads, timers or global mutable state live here.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::time::Instant;

/// Immutable plan identity for one real send round, fixed before any resume
/// filtering removes already-present blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoundPlan {
    /// Number of distinct source files in the original task plan (directories
    /// are not files and are not counted).
    pub planned_files: u64,
    /// Sum of original source file sizes before resume filtering.
    pub planned_bytes: u64,
    /// Bytes already present on the phone according to the real RESUME_STATE
    /// bitmap for those original planned files (the resume baseline). This is
    /// never counted as bytes written by this PC in this round.
    pub resumed_bytes: u64,
    /// Actual transfer channel names in channel-index order for this round.
    pub channels: Vec<String>,
    /// Original source roots requested by the phone for this round (files or
    /// folders on this PC). Display/diagnostic only: used by CPUI's send-history
    /// "open file location" action; never sent over the wire or used as proof.
    pub source_paths: Vec<String>,
}

/// Cumulative real socket bytes written by one channel index in this round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelWritten {
    pub channel: u8,
    pub written_bytes: u64,
    pub blocks_written: u64,
}

/// Cumulative payload bytes written for the most recently updated file.
/// These are local new bytes only (resume baseline excluded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileWritten {
    pub dest: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_blocks: u64,
    pub total_blocks: u64,
}

/// One cumulative read-only sample of a real send round. Every byte field is
/// derived only from successful send_task writes; counters saturate and never
/// imply delivery, verification or completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoundSample {
    pub written_bytes: u64,
    pub blocks_written: u64,
    pub channels: Vec<ChannelWritten>,
    pub current_file: Option<FileWritten>,
}

/// Telemetry event payload. Started carries the immutable plan; Progress is a
/// cumulative sample stamped with the real monotonic publish time; Stopped is
/// a neutral end-of-telemetry marker only.
#[derive(Clone, Debug, PartialEq)]
pub enum EventKind {
    Started(RoundPlan),
    Progress(RoundSample),
    Stopped,
}

/// One event in channel sequence order. device is the exact full Session key;
/// generation is the channel's bound engine generation; round_id is the
/// originating send_terminal receipt operation.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub generation: u64,
    pub sequence: u64,
    pub round_id: u64,
    pub device: String,
    pub at: Instant,
    pub kind: EventKind,
}

/// One non-blocking drain snapshot. loss reports at least one omitted event
/// since the previous successful drain (capacity, contention or exhaustion).
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    pub generation: u64,
    pub loss: bool,
    pub events: Vec<Event>,
}

/// Weak, cloneable handle injected into a Session.
#[derive(Clone)]
pub struct Publisher {
    shared: Weak<Shared>,
}

/// Exclusive consumer owned by EngineLifecycle's ActiveRun for one generation.
pub struct Subscription {
    shared: Arc<Shared>,
}

/// Cloneable per-round reporter moved into send channel threads.
#[derive(Clone)]
pub struct RoundReporter {
    round: Arc<RoundShared>,
}

/// Primary per-round guard held by handle_send. Dropping it ends telemetry.
pub struct RoundGuard {
    round: Arc<RoundShared>,
}

struct Shared {
    generation: u64,
    state: Mutex<ChannelState>,
    loss: AtomicBool,
    closed: AtomicBool,
}

struct ChannelState {
    capacity: usize,
    queue: VecDeque<Event>,
    next_sequence: u64,
}

struct RoundShared {
    shared: Weak<Shared>,
    round_id: u64,
    device: String,
    inner: Mutex<RoundInner>,
}

struct RoundInner {
    accepting: bool,
    sample: RoundSample,
    files: BTreeMap<String, FileWritten>,
}

/// Create one independent bounded telemetry channel bound to generation.
pub fn channel(generation: u64, capacity: usize) -> (Publisher, Subscription) {
    let shared = Arc::new(Shared {
        generation,
        state: Mutex::new(ChannelState {
            capacity,
            queue: VecDeque::new(),
            next_sequence: 1,
        }),
        loss: AtomicBool::new(false),
        closed: AtomicBool::new(false),
    });
    (
        Publisher {
            shared: Arc::downgrade(&shared),
        },
        Subscription { shared },
    )
}

impl Publisher {
    /// Begin one real send round with a positive unique round id and exact
    /// nonempty device key. The Started event must fit in the bounded queue;
    /// otherwise None is returned (loss is recorded) and no round exists.
    pub fn begin_round(&self, round_id: u64, device: &str, plan: RoundPlan) -> Option<RoundGuard> {
        if round_id == 0 || device.is_empty() || plan.channels.len() > u8::MAX as usize + 1 {
            return None;
        }
        let shared = self.shared.upgrade()?;
        if shared.closed.load(Ordering::Acquire) {
            return None;
        }
        let channels = plan
            .channels
            .iter()
            .enumerate()
            .map(|(index, _)| ChannelWritten {
                channel: index as u8,
                written_bytes: 0,
                blocks_written: 0,
            })
            .collect();
        let round = Arc::new(RoundShared {
            shared: self.shared.clone(),
            round_id,
            device: device.to_owned(),
            inner: Mutex::new(RoundInner {
                accepting: true,
                sample: RoundSample {
                    written_bytes: 0,
                    blocks_written: 0,
                    channels,
                    current_file: None,
                },
                files: BTreeMap::new(),
            }),
        });
        if !shared.push(round_id, device, EventKind::Started(plan), Instant::now()) {
            return None;
        }
        Some(RoundGuard { round })
    }
}

impl RoundGuard {
    /// Cheap cloneable reporter for the real send worker threads of this round.
    pub fn reporter(&self) -> RoundReporter {
        RoundReporter {
            round: Arc::clone(&self.round),
        }
    }
}

impl Drop for RoundGuard {
    fn drop(&mut self) {
        let mut inner = lock_round(&self.round);
        if !inner.accepting {
            return;
        }
        inner.accepting = false;
        if let Some(shared) = self.round.shared.upgrade() {
            // Holding the round lock keeps this neutral marker ordered after
            // every Progress that was already accepted by a worker.
            let _ = shared.push(
                self.round.round_id,
                &self.round.device,
                EventKind::Stopped,
                Instant::now(),
            );
        }
    }
}

impl RoundReporter {
    /// Record one payload block only after send_task wrote and flushed it to
    /// the local transfer socket. Never called for folders, planned bytes or
    /// bytes merely queued in memory.
    pub fn record_written(&self, channel: u8, dest: &str, total_bytes: u64, block_bytes: u64) {
        if dest.is_empty() {
            return;
        }
        let round = &self.round;
        let mut inner = lock_round(round);
        if !inner.accepting {
            return;
        }
        if let Some(slot) = inner.sample.channels.get_mut(channel as usize) {
            slot.written_bytes = slot.written_bytes.saturating_add(block_bytes);
            slot.blocks_written = slot.blocks_written.saturating_add(1);
        }
        inner.sample.written_bytes = inner.sample.written_bytes.saturating_add(block_bytes);
        inner.sample.blocks_written = inner.sample.blocks_written.saturating_add(1);
        let total_blocks = if total_bytes == 0 {
            0
        } else {
            total_bytes.div_ceil(crate::proto::BLOCK_SIZE)
        };
        let entry = inner
            .files
            .entry(dest.to_owned())
            .or_insert_with(|| FileWritten {
                dest: dest.to_owned(),
                done_bytes: 0,
                total_bytes,
                done_blocks: 0,
                total_blocks,
            });
        entry.done_bytes = entry
            .done_bytes
            .saturating_add(block_bytes)
            .min(total_bytes);
        entry.done_blocks = entry.done_blocks.saturating_add(1).min(total_blocks);
        entry.total_bytes = total_bytes;
        entry.total_blocks = total_blocks;
        let current = entry.clone();
        inner.sample.current_file = Some(current);
        let sample = inner.sample.clone();
        if let Some(shared) = round.shared.upgrade() {
            // Still under the round lock: Drop cannot enqueue Stopped first.
            let _ = shared.push(
                round.round_id,
                &round.device,
                EventKind::Progress(sample),
                Instant::now(),
            );
        }
    }

    /// Round id bound to this reporter (same as its send terminal operation).
    pub fn round_id(&self) -> u64 {
        self.round.round_id
    }

    /// Exact opaque Session key bound to this reporter.
    pub fn device(&self) -> &str {
        &self.round.device
    }
}

fn lock_round(round: &RoundShared) -> MutexGuard<'_, RoundInner> {
    round
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Subscription {
    /// Non-blocking drain. Try_lock failure returns an empty loss=false batch
    /// and leaves events/loss untouched for the next tick.
    pub fn drain(&mut self) -> Batch {
        let mut state = match self.shared.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => {
                return Batch {
                    generation: self.shared.generation,
                    loss: false,
                    events: Vec::new(),
                };
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                self.shared.loss.store(true, Ordering::Release);
                poisoned.into_inner()
            }
        };
        let loss = self.shared.loss.swap(false, Ordering::AcqRel);
        let events = state.queue.drain(..).collect();
        Batch {
            generation: self.shared.generation,
            loss,
            events,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
    }
}

impl Shared {
    fn try_producer_state(&self) -> Option<MutexGuard<'_, ChannelState>> {
        match self.state.try_lock() {
            Ok(state) => Some(state),
            Err(TryLockError::WouldBlock) => {
                self.loss.store(true, Ordering::Release);
                None
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                self.loss.store(true, Ordering::Release);
                Some(poisoned.into_inner())
            }
        }
    }

    fn push(&self, round_id: u64, device: &str, kind: EventKind, at: Instant) -> bool {
        let Some(mut state) = self.try_producer_state() else {
            return false;
        };
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        if state.queue.len() >= state.capacity || state.next_sequence == 0 {
            self.loss.store(true, Ordering::Release);
            return false;
        }
        let sequence = state.next_sequence;
        state.next_sequence = sequence.checked_add(1).unwrap_or(0);
        state.queue.push_back(Event {
            generation: self.generation,
            sequence,
            round_id,
            device: device.to_owned(),
            at,
            kind,
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::thread;

    fn plan(files: u64, bytes: u64, resumed: u64, channels: &[&str]) -> RoundPlan {
        RoundPlan {
            planned_files: files,
            planned_bytes: bytes,
            resumed_bytes: resumed,
            channels: channels.iter().map(|name| (*name).to_owned()).collect(),
            source_paths: Vec::new(),
        }
    }

    #[test]
    fn real_round_publishes_plan_cumulative_socket_bytes_and_neutral_stop() {
        let (publisher, mut subscription) = channel(17, 16);
        let guard = publisher
            .begin_round(
                1,
                "USB-REAL / exact key",
                plan(2, 2 * crate::proto::BLOCK_SIZE, 100, &["USB_ADB", "wlan0"]),
            )
            .expect("empty channel accepts round");
        let first = guard.reporter();
        let second = first.clone();
        assert_eq!(first.round_id(), 1);
        assert_eq!(first.device(), "USB-REAL / exact key");

        // Initial Started only; no bytes invented for plan.
        let batch = subscription.drain();
        assert_eq!(batch.generation, 17);
        assert!(!batch.loss);
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].round_id, 1);
        assert_eq!(batch.events[0].device, "USB-REAL / exact key");
        assert!(matches!(batch.events[0].kind, EventKind::Started(_)));

        let file_total = crate::proto::BLOCK_SIZE + 300;
        first.record_written(0, "/phone/a.bin", file_total, 200);
        second.record_written(1, "/phone/a.bin", file_total, 100);
        drop(guard);
        // Late reporter after primary guard drop is ignored.
        first.record_written(0, "/phone/a.bin", file_total, 50);

        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(batch.events.len(), 3);
        assert!(matches!(batch.events[1].kind, EventKind::Progress(_)));
        let EventKind::Progress(sample) = &batch.events[1].kind else {
            panic!("expected progress");
        };
        assert_eq!(sample.written_bytes, 300);
        assert_eq!(sample.blocks_written, 2);
        assert_eq!(sample.channels[0].written_bytes, 200);
        assert_eq!(sample.channels[1].written_bytes, 100);
        assert_eq!(sample.channels[0].blocks_written, 1);
        let file = sample.current_file.as_ref().expect("current file");
        assert_eq!(file.dest, "/phone/a.bin");
        assert_eq!(file.done_bytes, 300);
        assert_eq!(file.total_bytes, file_total);
        assert_eq!(file.done_blocks, 2);
        assert_eq!(file.total_blocks, 2);
        assert_eq!(batch.events[2].kind, EventKind::Stopped);
        assert!(batch
            .events
            .windows(2)
            .all(|w| w[1].sequence == w[0].sequence + 1));
        assert!(subscription.drain().events.is_empty());
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn invalid_identity_is_refused_without_fabricating_a_round() {
        let (publisher, mut subscription) = channel(3, 4);
        assert!(publisher
            .begin_round(0, "dev", plan(1, 1, 0, &["lan"]))
            .is_none());
        assert!(publisher
            .begin_round(1, "", plan(1, 1, 0, &["lan"]))
            .is_none());
        assert!(subscription.drain().events.is_empty());
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn rounds_are_isolated_by_id_device_and_plan_and_stop_only_their_own_guard() {
        let (publisher, mut subscription) = channel(9, 32);
        let round_a = publisher
            .begin_round(1, "dev-A", plan(1, 100, 20, &["A0"]))
            .expect("round A");
        let round_b = publisher
            .begin_round(2, "dev-B", plan(3, 900, 0, &["B0", "B1"]))
            .expect("round B");
        let reporter_a = round_a.reporter();
        let reporter_b = round_b.reporter();
        reporter_a.record_written(0, "a.bin", 100, 60);
        reporter_b.record_written(0, "b.bin", 900, 400);
        drop(round_a);
        // Round B keeps accepting independently after A stopped.
        reporter_a.record_written(0, "a.bin", 100, 40);
        reporter_b.record_written(1, "b.bin", 900, 50);
        let batch = subscription.drain();
        assert!(!batch.loss);
        let kinds: Vec<_> = batch
            .events
            .iter()
            .map(|event| {
                (
                    event.round_id,
                    event.device.as_str(),
                    matches!(&event.kind, EventKind::Started(_)),
                    matches!(&event.kind, EventKind::Progress(_)),
                    matches!(&event.kind, EventKind::Stopped),
                )
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                (1, "dev-A", true, false, false),
                (2, "dev-B", true, false, false),
                (1, "dev-A", false, true, false),
                (2, "dev-B", false, true, false),
                (1, "dev-A", false, false, true),
                (2, "dev-B", false, true, false),
            ]
        );
        let mut last_a = None;
        let mut last_b = None;
        for event in &batch.events {
            if let EventKind::Progress(sample) = &event.kind {
                if event.round_id == 1 {
                    last_a = Some(sample.clone());
                } else {
                    last_b = Some(sample.clone());
                }
            }
        }
        assert_eq!(
            last_a.unwrap().written_bytes,
            60,
            "late A write after A guard was ignored"
        );
        let b = last_b.unwrap();
        assert_eq!(b.written_bytes, 450);
        assert_eq!(b.channels.len(), 2);
        assert_eq!(b.channels[0].written_bytes, 400);
        assert_eq!(b.channels[1].written_bytes, 50);
        assert!(b.current_file.as_ref().unwrap().dest == "b.bin");
        drop(round_b);
        let final_batch = subscription.drain();
        assert_eq!(final_batch.events.len(), 1);
        assert_eq!(final_batch.events[0].round_id, 2);
        assert_eq!(final_batch.events[0].kind, EventKind::Stopped);
    }

    #[test]
    fn bounded_queue_never_overwrites_old_events_and_reports_loss_while_latest_state_stays_cumulative(
    ) {
        let (publisher, mut subscription) = channel(4, 2);
        let guard = publisher
            .begin_round(7, "dev", plan(1, 1000, 0, &["c0"]))
            .expect("started fits");
        let reporter = guard.reporter();
        reporter.record_written(0, "f.bin", 1000, 100); // fills second slot
        reporter.record_written(0, "f.bin", 1000, 200); // dropped, loss set
        let batch = subscription.drain();
        assert!(batch.loss);
        assert_eq!(batch.events.len(), 2);
        assert!(matches!(batch.events[0].kind, EventKind::Started(_)));
        let EventKind::Progress(first) = &batch.events[1].kind else {
            panic!("progress")
        };
        assert_eq!(first.written_bytes, 100);
        assert!(!subscription.drain().loss);
        // Cumulative state advanced even though the middle event was refused.
        reporter.record_written(0, "f.bin", 1000, 300);
        let batch = subscription.drain();
        assert!(!batch.loss);
        let EventKind::Progress(second) = &batch.events[0].kind else {
            panic!("progress")
        };
        assert_eq!(second.written_bytes, 600);
        // Fill one slot then drop must still leave capacity for Stopped loss report.
        reporter.record_written(0, "f.bin", 1000, 400); // slot1
        reporter.record_written(0, "f.bin", 1000, 500); // slot2
        drop(guard); // Stopped refused -> loss set, reporters dead
        let batch = subscription.drain();
        assert!(batch.loss);
        assert_eq!(batch.events.len(), 2);
        assert!(batch
            .events
            .iter()
            .all(|e| !matches!(e.kind, EventKind::Stopped)));
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn closed_subscription_refuses_new_rounds_and_reporter_drop_is_safe() {
        let (publisher, mut subscription) = channel(2, 4);
        let guard = publisher
            .begin_round(1, "dev", plan(1, 10, 0, &["c"]))
            .expect("open");
        let reporter = guard.reporter();
        subscriber_drain(&mut subscription);
        drop(subscription);
        assert!(publisher
            .begin_round(2, "dev", plan(1, 10, 0, &["c"]))
            .is_none());
        reporter.record_written(0, "f", 10, 5); // closed: silently no observer
        drop(guard); // safe no-op upgrade failure
    }

    fn subscriber_drain(subscription: &mut Subscription) -> Batch {
        subscription.drain()
    }

    #[test]
    fn zero_capacity_accepts_no_round_and_flags_loss() {
        let (publisher, mut subscription) = channel(8, 0);
        assert!(publisher
            .begin_round(1, "dev", plan(1, 1, 0, &["c"]))
            .is_none());
        let batch = subscription.drain();
        assert!(batch.loss);
        assert!(batch.events.is_empty());
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn saturated_counters_stay_bounded_and_raw_full_bytes_are_only_neutral_stopped() {
        let (publisher, mut subscription) = channel(6, 16);
        let guard = publisher
            .begin_round(1, "dev", plan(1, u64::MAX, 5, &["c"]))
            .expect("round");
        let reporter = guard.reporter();
        reporter.record_written(0, "huge", u64::MAX, u64::MAX);
        reporter.record_written(0, "huge", u64::MAX, u64::MAX);
        drop(guard);
        let batch = subscription.drain();
        assert!(!batch.loss);
        let mut last = None;
        for event in &batch.events {
            match &event.kind {
                EventKind::Progress(sample) => last = Some(sample.clone()),
                EventKind::Stopped => {}
                EventKind::Started(_) => {}
            }
        }
        let sample = last.expect("progress");
        assert_eq!(sample.written_bytes, u64::MAX);
        assert_eq!(sample.blocks_written, 2);
        assert_eq!(sample.channels[0].written_bytes, u64::MAX);
        let file = sample.current_file.unwrap();
        assert_eq!(file.done_bytes, u64::MAX);
        assert!(!matches!(
            batch.events.last().unwrap().kind,
            EventKind::Progress(_)
        ));
        assert_eq!(batch.events.last().unwrap().kind, EventKind::Stopped);
    }

    #[test]
    fn back_to_back_same_device_round_ids_start_cold_and_never_share_cumulative_bytes() {
        let (publisher, mut subscription) = channel(22, 16);
        let round_one = publisher
            .begin_round(1, "same-device", plan(1, 100, 0, &["lan"]))
            .expect("round one");
        round_one
            .reporter()
            .record_written(0, "first.bin", 100, 100);
        drop(round_one);
        let first = subscription.drain();
        assert!(!first.loss);
        assert_eq!(first.events.len(), 3);
        assert!(first.events.iter().all(|event| event.round_id == 1));
        let last_first = first.events[1].kind.clone();
        let EventKind::Progress(sample) = last_first else {
            panic!("progress")
        };
        assert_eq!(sample.written_bytes, 100);

        // Back-to-back second round on the exact same device with a fresh round id.
        let round_two = publisher
            .begin_round(2, "same-device", plan(2, 600, 50, &["lan0", "lan1"]))
            .expect("round two");
        round_two
            .reporter()
            .record_written(1, "second.bin", 600, 20);
        let mid = subscription.drain();
        assert!(!mid.loss);
        assert_eq!(mid.events.len(), 2);
        assert!(mid.events.iter().all(|event| event.round_id == 2));
        let EventKind::Progress(fresh) = &mid.events[1].kind else {
            panic!("progress")
        };
        assert_eq!(
            fresh.written_bytes, 20,
            "new round starts cold, never inherits 100 bytes"
        );
        assert_eq!(fresh.blocks_written, 1);
        assert_eq!(fresh.channels.len(), 2);
        assert_eq!(fresh.channels[0].written_bytes, 0);
        assert_eq!(fresh.channels[1].written_bytes, 20);
        assert_eq!(fresh.current_file.as_ref().unwrap().dest, "second.bin");
        assert_eq!(fresh.current_file.as_ref().unwrap().done_bytes, 20);
        drop(round_two);
        let tail = subscription.drain();
        assert_eq!(tail.events.len(), 1);
        assert_eq!(tail.events[0].round_id, 2);
        assert_eq!(tail.events[0].kind, EventKind::Stopped);
    }

    #[test]
    fn handles_are_send_sync_and_concurrent_reporters_serialize_cumulative_bytes() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Publisher>();
        assert_send_sync::<Subscription>();
        assert_send_sync::<RoundGuard>();
        assert_send_sync::<RoundReporter>();
        assert_send_sync::<Batch>();
        assert_send_sync::<Event>();

        let (publisher, mut subscription) = channel(31, 512);
        let guard = publisher
            .begin_round(5, "dev-multi", plan(1, 8 * 1000, 0, &["c0", "c1"]))
            .expect("round");
        let accepted = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for channel_index in 0..2u8 {
            let reporter = guard.reporter();
            let accepted = Arc::clone(&accepted);
            handles.push(thread::spawn(move || {
                for _ in 0..50 {
                    reporter.record_written(channel_index, "multi.bin", 8 * 1000, 80);
                    accepted.fetch_add(1, AtomicOrdering::Release);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("reporter thread");
        }
        assert_eq!(accepted.load(AtomicOrdering::Acquire), 100);
        drop(guard);
        let batch = subscription.drain();
        assert!(!batch.loss, "capacity fits all interleaved events");
        let mut final_sample = None;
        for event in &batch.events {
            if let EventKind::Progress(sample) = &event.kind {
                final_sample = Some(sample.clone());
            }
        }
        let sample = final_sample.expect("progress");
        assert_eq!(sample.written_bytes, 8000);
        assert_eq!(sample.blocks_written, 100);
        assert_eq!(sample.channels[0].written_bytes, 4000);
        assert_eq!(sample.channels[1].written_bytes, 4000);
        assert_eq!(sample.current_file.unwrap().done_bytes, 8000);
        assert_eq!(batch.events.last().unwrap().kind, EventKind::Stopped);
    }
}
