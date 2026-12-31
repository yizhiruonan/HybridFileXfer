//! GUI-neutral lifecycle for the new multi-device receive engine.
//!
//! This module wraps only the public hfx_receiver config/engine surface. It does
//! not use Slint, CPUI, Win32, the tray, the registry, shortcuts, or any global
//! production path. The host supplies the Config, its isolated config path and
//! the adb search directory; Start receives the receive directory explicitly.
//!
//! Construction and polling never start an engine. Only an explicit
//! EngineLifecycle::start call from Stopped starts one worker. Explicit stops
//! are asynchronous for the caller: request_stop sets the stop flag and returns,
//! and the dedicated reaper thread joins the engine worker before a Stopped
//! event is published. A new start is rejected while Stopping, so a second
//! engine generation can never overlap an unjoined one. Dropping a still-live
//! lifecycle is a synchronous safety net which signals stop and joins.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use hfx_receiver::config::Config;
use hfx_receiver::engine::{self, ConnectMode, EngineOptions, EngineState, MultiStateSink};
use hfx_receiver::receive_terminal::{self, Batch, Subscription};
use hfx_receiver::send_progress::{
    self as send_progress, Batch as SendProgressBatch, Subscription as SendProgressSubscription,
};
use hfx_receiver::send_terminal::{self, Batch as SendBatch, Subscription as SendSubscription};

/// Maximum queued terminal-event slots for one engine generation. The channel
/// allocates lazily; overflow is reported by `Batch::loss`, never evicted.
const RECEIPT_CHANNEL_CAPACITY: usize = 256;

/// Maximum queued terminal-event slots for the send-direction channel of one
/// engine generation. It is a separate bounded channel with its own FIFO and
/// counters; it never shares capacity, sequence numbers or loss state with
/// the receive-direction channel above.
const SEND_RECEIPT_CHANNEL_CAPACITY: usize = 256;

/// Maximum queued per-round send telemetry events for one generation. A
/// separate bounded channel with its own FIFO/loss state, independent of both
/// receipt directions and of the legacy global PROGRESS.
const SEND_PROGRESS_CHANNEL_CAPACITY: usize = 256;

/// One engine worker invocation. Production uses engine::run_multi; tests
/// inject a local-only fake and never touch the network or a real engine.
type Runner = Arc<dyn Fn(EngineOptions, Arc<AtomicBool>, usize, MultiStateSink) + Send + Sync>;

/// Persists the externally supplied isolated Config at the externally supplied
/// isolated path. Production uses Config::save; tests inject a recorder.
type ConfigSaver = Arc<dyn Fn(&Config, &Path) -> io::Result<()> + Send + Sync>;

/// Host-visible lifecycle phase. Running means one engine worker generation is
/// alive; Stopping means stop was requested and its join has not completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecyclePhase {
    Stopped,
    Running,
    Stopping,
}

/// Whether the engine worker returned normally or unwound when it was joined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReapOutcome {
    Finished,
    Panicked,
}

/// One poll result. The snapshot is always the state after all queued input was
/// applied; events are the new facts observed since the previous poll.
#[derive(Clone, Debug, PartialEq)]
pub struct LifecycleUpdate {
    pub snapshot: LifecycleSnapshot,
    pub events: Vec<LifecycleEvent>,
    pub changed: bool,
    /// One non-blocking drain from this generation's unique receipt
    /// subscription. Present only while the worker is actually `Running`,
    /// before it is observed stopping or joined. `None` while stopped or
    /// draining; the host binds it with `live_generation(&snapshot)` before
    /// ingesting. Empty `events` is not stream end; overflow sets `loss`.
    pub receipt_batch: Option<Batch>,
    /// One non-blocking drain from this generation's unique send-terminal
    /// subscription (computer → phone authoritative receipt). Present only while
    /// the worker is actually `Running`; `None` while stopping/stopped. It is a
    /// different channel from `receipt_batch`: independent capacity, FIFO and
    /// sequence numbers. Empty `events` is not stream end or success; overflow
    /// sets `loss`.
    pub send_batch: Option<SendBatch>,
    /// One non-blocking drain from this generation's unique send-progress
    /// telemetry subscription. Present only while actually Running. These are
    /// cumulative local socket-write samples, never terminal success proof.
    pub send_progress_batch: Option<SendProgressBatch>,
}

/// GUI-neutral projection of the live engine.
///
/// sessions is keyed by the exact session key delivered by the engine sink:
/// adb serials, ip:port strings for manual/LAN sessions, and the engine's empty
/// key for its final Stopped callback. Keys are never trimmed or normalized.
/// A non-Stopped state inserts or replaces that key; Stopped removes only that
/// key. This mirrors the baseline GUI tick. Start, explicit stop completion and
/// natural worker exit clear the whole projection.
#[derive(Clone, Debug, PartialEq)]
pub struct LifecycleSnapshot {
    pub phase: LifecyclePhase,
    /// Generation of the current worker. Present while Running or Stopping,
    /// absent after the worker has been joined and the lifecycle is Stopped.
    pub generation: Option<u64>,
    pub sessions: BTreeMap<String, EngineState>,
}

impl LifecycleSnapshot {
    pub fn is_stopped(&self) -> bool {
        self.phase == LifecyclePhase::Stopped
    }

    pub fn is_running(&self) -> bool {
        self.phase == LifecyclePhase::Running
    }

    pub fn is_stopping(&self) -> bool {
        self.phase == LifecyclePhase::Stopping
    }
}

/// Pollable facts emitted by the lifecycle.
///
/// Once StopRequested is emitted, late session callbacks from the draining
/// engine are ignored (the baseline GUI likewise refused to show them as live).
/// Consumer state should clear its session projection on StopRequested or
/// Stopped. Stopped is emitted only after the engine worker join returned.
#[derive(Clone, Debug, PartialEq)]
pub enum LifecycleEvent {
    Started {
        generation: u64,
    },
    SessionState {
        generation: u64,
        key: String,
        state: EngineState,
    },
    StopRequested {
        generation: u64,
    },
    Stopped {
        generation: u64,
        requested: bool,
        outcome: ReapOutcome,
    },
}

/// Why an explicit Start did not begin a new generation.
#[derive(Debug)]
pub enum StartError {
    AlreadyRunning { generation: u64 },
    AlreadyStopping { generation: u64 },
    ConfigSaveFailed(io::Error),
    HostPreparationRefused,
    SpawnFailed(io::Error),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::AlreadyRunning { generation } => {
                write!(f, "engine generation {generation} is already running")
            }
            StartError::AlreadyStopping { generation } => {
                write!(f, "engine generation {generation} is still stopping")
            }
            StartError::ConfigSaveFailed(error) => write!(f, "无法保存隔离试用配置：{error}"),
            StartError::HostPreparationRefused => write!(f, "本轮试用启动条件已失效"),
            StartError::SpawnFailed(error) => write!(f, "could not start engine worker: {error}"),
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StartError::ConfigSaveFailed(error) | StartError::SpawnFailed(error) => Some(error),
            _ => None,
        }
    }
}

/// Result of asking to stop. Only Requested changes Running to Stopping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopRequestOutcome {
    Requested { generation: u64 },
    AlreadyStopping { generation: u64 },
    NotRunning,
}

enum Incoming {
    Session {
        generation: u64,
        key: String,
        state: EngineState,
    },
    Joined {
        generation: u64,
        outcome: ReapOutcome,
    },
}

struct ActiveRun {
    generation: u64,
    stop: Arc<AtomicBool>,
    incoming: Receiver<Incoming>,
    reaper: Option<JoinHandle<()>>,
    /// The only consumer of this generation's receipt channel. It is created
    /// with the worker generation, never cloned or shared across generations,
    /// and dropped with `ActiveRun` when the worker is joined/retired.
    receipts: Subscription,
    /// The only consumer of this generation's independent send-terminal
    /// channel. Same lifetime rules as `receipts`, but never interchangeable
    /// with it and never sharing its capacity, FIFO or counters.
    send_receipts: SendSubscription,
    /// Unique consumer of this generation's additive per-round send telemetry.
    send_progress: SendProgressSubscription,
}

/// Owns at most one engine generation. All engine callbacks arrive over a
/// per-generation channel, so snapshots never mix two generations.
pub struct EngineLifecycle {
    config: Config,
    config_path: PathBuf,
    adb_search_dir: PathBuf,
    runner: Runner,
    saver: ConfigSaver,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
    active: Option<ActiveRun>,
    phase: LifecyclePhase,
    sessions: BTreeMap<String, EngineState>,
    pending_events: Vec<LifecycleEvent>,
    next_generation: u64,
}

impl EngineLifecycle {
    /// Build a stopped lifecycle using the real public engine entry. No worker,
    /// network action, or Config::save occurs here; Start is still required.
    pub fn new(
        config: Config,
        config_path: impl Into<PathBuf>,
        adb_search_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::new_with_saver(config, config_path, adb_search_dir, Config::save)
    }

    /// Attach the native pilot's path validation to every save operation,
    /// while using the same existing receiver runner.
    pub(super) fn new_with_saver(
        config: Config,
        config_path: impl Into<PathBuf>,
        adb_search_dir: impl Into<PathBuf>,
        save: impl Fn(&Config, &Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        let runner: Runner = Arc::new(engine::run_multi);
        let saver: ConfigSaver = Arc::new(save);
        Self::with_backend(
            config,
            config_path.into(),
            adb_search_dir.into(),
            runner,
            saver,
        )
    }

    fn with_backend(
        config: Config,
        config_path: PathBuf,
        adb_search_dir: PathBuf,
        runner: Runner,
        saver: ConfigSaver,
    ) -> Self {
        Self {
            config,
            config_path,
            adb_search_dir,
            runner,
            saver,
            notify: None,
            active: None,
            phase: LifecyclePhase::Stopped,
            sessions: BTreeMap::new(),
            pending_events: Vec::new(),
            next_generation: 0,
        }
    }

    /// The isolated Config owned by this lifecycle. Start updates receive_dir
    /// and port exactly like the baseline GUI's start_engine; all other fields
    /// are left as supplied by the host and are passed to the engine unchanged.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Called before Start so a background status/result can wake the native
    /// application even when the primary window is minimized.
    pub(super) fn set_notifier(&mut self, notify: impl Fn() + Send + Sync + 'static) {
        self.notify = Some(Arc::new(notify));
    }

    /// Commit a GUI setting to the isolated profile; never change the effective
    /// in-memory setting if persistence fails. The existing schema is retained.
    pub(super) fn edit_config(&mut self, edit: impl FnOnce(&mut Config)) -> io::Result<()> {
        let mut candidate = self.config.clone();
        edit(&mut candidate);
        (self.saver)(&candidate, &self.config_path)?;
        self.config = candidate;
        Ok(())
    }

    pub fn phase(&self) -> LifecyclePhase {
        self.phase
    }

    /// Cheap point-in-time copy for hosts which do not need newly drained
    /// events. poll performs the channel drain and returns the same shape.
    pub fn snapshot(&self) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase: self.phase,
            generation: self.active.as_ref().map(|active| active.generation),
            sessions: self.sessions.clone(),
        }
    }

    /// Explicit host Start. It is accepted only from Stopped, never while a
    /// previous worker is Stopping. Save and publish the isolated configuration
    /// before allocating a generation. Unlike the baseline GUI, a failed or
    /// rejected isolated save does not launch a worker or publish the draft.
    pub fn start(
        &mut self,
        mode: ConnectMode,
        port: u16,
        receive_dir: PathBuf,
    ) -> Result<u64, StartError> {
        self.start_after_save(mode, port, receive_dir, |_| true)
    }

    /// Lets the pilot prepare its process-local state only after a guarded
    /// configuration save, still before any worker can enter the receiver.
    pub(super) fn start_after_save(
        &mut self,
        mode: ConnectMode,
        port: u16,
        receive_dir: PathBuf,
        prepare: impl FnOnce(&Self) -> bool,
    ) -> Result<u64, StartError> {
        match self.phase {
            LifecyclePhase::Running => {
                return Err(StartError::AlreadyRunning {
                    generation: self
                        .active
                        .as_ref()
                        .map(|active| active.generation)
                        .unwrap_or(self.next_generation),
                });
            }
            LifecyclePhase::Stopping => {
                return Err(StartError::AlreadyStopping {
                    generation: self
                        .active
                        .as_ref()
                        .map(|active| active.generation)
                        .unwrap_or(self.next_generation),
                });
            }
            LifecyclePhase::Stopped => {}
        }

        self.edit_config(|candidate| {
            candidate.receive_dir = receive_dir;
            candidate.port = port;
        })
        .map_err(StartError::ConfigSaveFailed)?;
        if !prepare(self) {
            return Err(StartError::HostPreparationRefused);
        }

        self.next_generation = self.next_generation.wrapping_add(1);
        if self.next_generation == 0 {
            self.next_generation = 1;
        }
        let generation = self.next_generation;
        // One fresh bounded inbox for this exact worker generation. Clones of
        // this Publisher travel through EngineOptions into every Session; the
        // single Subscription stays in ActiveRun until this worker is joined.
        let (receipt_publisher, receipt_subscription) =
            receive_terminal::channel(generation, RECEIPT_CHANNEL_CAPACITY);
        // Send receipts are a second, independent channel for this same worker
        // generation: fresh capacity, FIFO, operation/sequence counters and loss
        // flag. Only the publisher clone travels through EngineOptions into the
        // Session which actually runs the phone-initiated send.
        let (send_publisher, send_subscription) =
            send_terminal::channel(generation, SEND_RECEIPT_CHANNEL_CAPACITY);
        let (send_progress_publisher, send_progress_subscription) =
            send_progress::channel(generation, SEND_PROGRESS_CHANNEL_CAPACITY);

        let mut options = engine::options_from_config(&self.config, mode, &self.adb_search_dir);
        options.receive_observer = Some(receipt_publisher);
        options.send_observer = Some(send_publisher);
        options.send_progress_observer = Some(send_progress_publisher);
        let max_devices = self.config.max_devices;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_runner = Arc::clone(&stop);
        let (incoming_tx, incoming_rx) = mpsc::channel::<Incoming>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), io::Error>>(1);
        let runner = Arc::clone(&self.runner);
        let sink_tx = incoming_tx.clone();
        let notify = self.notify.clone();
        let notify_engine = notify.clone();
        let sink: MultiStateSink = Arc::new(move |device: &str, state: EngineState| {
            let sent = sink_tx.send(Incoming::Session {
                generation,
                key: device.to_owned(),
                state,
            });
            if sent.is_ok() {
                if let Some(wake) = &notify_engine {
                    wake();
                }
            }
        });

        // The reaper is the only thread which joins this generation's worker.
        // It exists for the whole life of the worker, so an explicit stop only
        // has to set the flag. That keeps the join off whichever thread called
        // request_stop, including a UI thread. If the worker returns by itself,
        // the reaper still joins it and reports Joined.
        let reaper = match thread::Builder::new()
            .name(format!("hfx-lifecycle-reaper-{generation}"))
            .spawn(move || {
                let worker = thread::Builder::new()
                    .name(format!("hfx-engine-{generation}"))
                    .spawn(move || {
                        runner(options, stop_for_runner, max_devices, sink);
                    });
                match worker {
                    Ok(handle) => {
                        let _ = ready_tx.send(Ok(()));
                        let outcome = match handle.join() {
                            Ok(()) => ReapOutcome::Finished,
                            Err(_) => ReapOutcome::Panicked,
                        };
                        let sent = incoming_tx.send(Incoming::Joined {
                            generation,
                            outcome,
                        });
                        if sent.is_ok() {
                            if let Some(wake) = &notify {
                                wake();
                            }
                        }
                    }
                    Err(error) => {
                        // No worker exists in this arm, so there is nothing to
                        // join. Report the spawn failure to start synchronously.
                        let _ = ready_tx.send(Err(error));
                    }
                }
            }) {
            Ok(handle) => handle,
            Err(error) => return Err(StartError::SpawnFailed(error)),
        };

        match ready_rx.recv() {
            Ok(Ok(())) => {
                self.active = Some(ActiveRun {
                    generation,
                    stop,
                    incoming: incoming_rx,
                    reaper: Some(reaper),
                    receipts: receipt_subscription,
                    send_receipts: send_subscription,
                    send_progress: send_progress_subscription,
                });
                self.phase = LifecyclePhase::Running;
                self.sessions.clear();
                self.pending_events
                    .push(LifecycleEvent::Started { generation });
                Ok(generation)
            }
            Ok(Err(error)) => {
                let _ = reaper.join();
                Err(StartError::SpawnFailed(error))
            }
            Err(_) => {
                let _ = reaper.join();
                Err(StartError::SpawnFailed(io::Error::new(
                    io::ErrorKind::Other,
                    "engine lifecycle helper stopped before reporting readiness",
                )))
            }
        }
    }

    /// Ask the current generation to stop. This only stores the stop flag and
    /// returns; the reaper's join runs on its own thread. The visible session
    /// map is cleared immediately so draining callbacks cannot make the host
    /// look connected again. Stopped is published later by poll, after join.
    pub fn request_stop(&mut self) -> StopRequestOutcome {
        match self.phase {
            LifecyclePhase::Running => {
                let Some(active) = self.active.as_ref() else {
                    return StopRequestOutcome::NotRunning;
                };
                let generation = active.generation;
                active.stop.store(true, Ordering::Relaxed);
                self.phase = LifecyclePhase::Stopping;
                self.sessions.clear();
                self.pending_events
                    .push(LifecycleEvent::StopRequested { generation });
                StopRequestOutcome::Requested { generation }
            }
            LifecyclePhase::Stopping => StopRequestOutcome::AlreadyStopping {
                generation: self
                    .active
                    .as_ref()
                    .map(|active| active.generation)
                    .unwrap_or(self.next_generation),
            },
            LifecyclePhase::Stopped => StopRequestOutcome::NotRunning,
        }
    }

    /// Drain engine callbacks and join completion without blocking on the
    /// engine. This is safe to call every UI tick and is the only place where
    /// the lifecycle advances to Stopped after request_stop.
    pub fn poll(&mut self) -> LifecycleUpdate {
        let mut events = std::mem::take(&mut self.pending_events);
        let mut incoming = Vec::new();
        let mut disconnected = false;
        if let Some(active) = self.active.as_ref() {
            loop {
                match active.incoming.try_recv() {
                    Ok(message) => incoming.push(message),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        for message in incoming {
            match message {
                Incoming::Session {
                    generation,
                    key,
                    state,
                } => {
                    let Some(active) = self.active.as_ref() else {
                        continue;
                    };
                    if active.generation != generation || self.phase != LifecyclePhase::Running {
                        // Draining callbacks after stop are deliberately ignored.
                        continue;
                    }
                    if matches!(state, EngineState::Stopped) {
                        self.sessions.remove(&key);
                    } else {
                        self.sessions.insert(key.clone(), state.clone());
                    }
                    events.push(LifecycleEvent::SessionState {
                        generation,
                        key,
                        state,
                    });
                }
                Incoming::Joined {
                    generation,
                    outcome,
                } => {
                    let Some(active) = self.active.take() else {
                        continue;
                    };
                    debug_assert_eq!(active.generation, generation);
                    if let Some(reaper) = active.reaper {
                        let _ = reaper.join();
                    }
                    let requested = self.phase == LifecyclePhase::Stopping;
                    self.sessions.clear();
                    self.phase = LifecyclePhase::Stopped;
                    events.push(LifecycleEvent::Stopped {
                        generation,
                        requested,
                        outcome,
                    });
                }
            }
        }

        if disconnected {
            if let Some(active) = self.active.take() {
                // Defensive path: a helper which disappeared without Joined
                // must still be joined before the lifecycle reports Stopped.
                let outcome = match active.reaper.map(|reaper| reaper.join()) {
                    Some(Ok(())) => ReapOutcome::Finished,
                    _ => ReapOutcome::Panicked,
                };
                let requested = self.phase == LifecyclePhase::Stopping;
                self.sessions.clear();
                self.phase = LifecyclePhase::Stopped;
                events.push(LifecycleEvent::Stopped {
                    generation: active.generation,
                    requested,
                    outcome,
                });
            }
        }

        // Only a still-Running generation may hand receipt events to the
        // host. Once stopping is observed they are deliberately not exposed;
        // retiring/dropping ActiveRun closes the subscription, and any late
        // producer then sees a closed channel. Draining is non-blocking.
        let receipt_batch = if self.phase == LifecyclePhase::Running {
            self.active.as_mut().map(|active| active.receipts.drain())
        } else {
            None
        };
        let send_batch = if self.phase == LifecyclePhase::Running {
            self.active
                .as_mut()
                .map(|active| active.send_receipts.drain())
        } else {
            None
        };
        let send_progress_batch = if self.phase == LifecyclePhase::Running {
            self.active
                .as_mut()
                .map(|active| active.send_progress.drain())
        } else {
            None
        };

        LifecycleUpdate {
            snapshot: self.snapshot(),
            changed: !events.is_empty(),
            events,
            receipt_batch,
            send_batch,
            send_progress_batch,
        }
    }
}

impl Drop for EngineLifecycle {
    fn drop(&mut self) {
        if let Some(active) = self.active.take() {
            // Never detach a live engine worker. Hosts should request_stop and
            // poll to Stopped first; this synchronous join is the last resort.
            active.stop.store(true, Ordering::Relaxed);
            if let Some(reaper) = active.reaper {
                let _ = reaper.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn failed_setting_save_keeps_the_previous_effective_config() {
        let runner: Runner = Arc::new(|_, _, _, _| panic!("a setting must not start reception"));
        let saver: ConfigSaver = Arc::new(|_, _| Err(io::Error::other("not writable")));
        let config = Config {
            speed_limit_mb: 31,
            ..Config::default()
        };
        let mut lifecycle =
            EngineLifecycle::with_backend(config, "unused.ini".into(), ".".into(), runner, saver);
        let result = lifecycle.edit_config(|candidate| candidate.speed_limit_mb = 4);
        assert_eq!(result.unwrap_err().to_string(), "not writable");
        assert_eq!(lifecycle.config().speed_limit_mb, 31);
        assert!(lifecycle.snapshot().is_stopped());
    }

    #[test]
    fn worker_events_wake_the_application_without_a_window_frame() {
        let runner: Runner = Arc::new(|_, _, _, sink| {
            sink("session-a", EngineState::Waiting("waiting".into()));
        });
        let saver: ConfigSaver = Arc::new(|_, _| Ok(()));
        let mut lifecycle = EngineLifecycle::with_backend(
            Config::default(),
            "unused.ini".into(),
            ".".into(),
            runner,
            saver,
        );
        let (tx, rx) = mpsc::channel();
        lifecycle.set_notifier(move || {
            let _ = tx.send(());
        });
        assert!(
            rx.try_recv().is_err(),
            "constructing a stopped host never wakes it"
        );
        lifecycle
            .start(ConnectMode::Auto, 5740, "unused-receive".into())
            .unwrap();
        rx.recv_timeout(Duration::from_secs(3))
            .expect("device state wake");
        rx.recv_timeout(Duration::from_secs(3))
            .expect("joined wake");
        let update = lifecycle.poll();
        assert!(update.snapshot.is_stopped());
        assert!(matches!(
            update.events.as_slice(),
            [
                LifecycleEvent::Started { .. },
                LifecycleEvent::SessionState { .. },
                LifecycleEvent::Stopped {
                    outcome: ReapOutcome::Finished,
                    ..
                }
            ]
        ));
    }

    struct Gate {
        open: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                open: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        fn wait(&self) {
            let mut open = self
                .open
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            while !*open {
                open = self
                    .cv
                    .wait(open)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        }

        fn release(&self) {
            *self
                .open
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = true;
            self.cv.notify_all();
        }
    }

    struct ReleaseOnDrop(Arc<Gate>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    fn gate() -> (Arc<Gate>, ReleaseOnDrop) {
        let gate = Arc::new(Gate::new());
        (Arc::clone(&gate), ReleaseOnDrop(gate))
    }

    struct Probe {
        options: EngineOptions,
        stop: Arc<AtomicBool>,
        max_devices: usize,
        sink: MultiStateSink,
    }

    #[derive(Clone, Default)]
    struct SaveLog {
        entries: Arc<Mutex<Vec<(Config, PathBuf)>>>,
    }

    impl SaveLog {
        fn ok_saver(&self) -> ConfigSaver {
            let entries = Arc::clone(&self.entries);
            Arc::new(move |config: &Config, path: &Path| {
                entries
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push((config.clone(), path.to_path_buf()));
                Ok(())
            })
        }

        fn entries(&self) -> Vec<(Config, PathBuf)> {
            self.entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }
    }

    fn isolated_config() -> Config {
        let mut config = Config::default();
        config.receive_dir = PathBuf::from("C:/hfx-isolated/old-receive");
        config.port = 5740;
        config.device = Some("SERIAL-A".to_string());
        config.service_component = "example.hfx.service/.Receiver".to_string();
        config.adb_path = Some(PathBuf::from("C:/hfx-isolated/adb.exe"));
        config.max_devices = 5;
        config.sendto = false;
        config.speed_limit_mb = 17;
        config
            .device_speed_limits
            .insert("192.168.1.7:5740".to_string(), 9);
        config.theme_mode = 2;
        config.use_system_accent = true;
        config
    }

    fn poll_until<F>(
        lifecycle: &mut EngineLifecycle,
        done: F,
    ) -> (LifecycleSnapshot, Vec<LifecycleEvent>)
    where
        F: Fn(&LifecycleSnapshot, &[LifecycleEvent]) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        loop {
            let update = lifecycle.poll();
            events.extend(update.events);
            if done(&update.snapshot, &events) {
                return (update.snapshot, events);
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for lifecycle; snapshot={:?} events={:?}",
                    update.snapshot, events
                );
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn construction_and_poll_never_start_engine_or_save_config() {
        let runner_calls = Arc::new(AtomicUsize::new(0));
        let runner_calls_for_thread = Arc::clone(&runner_calls);
        let runner: Runner = Arc::new(
            move |_options: EngineOptions,
                  _stop: Arc<AtomicBool>,
                  _max_devices: usize,
                  _sink: MultiStateSink| {
                runner_calls_for_thread.fetch_add(1, AtomicOrdering::SeqCst);
            },
        );
        let saves = Arc::new(AtomicUsize::new(0));
        let saves_for_thread = Arc::clone(&saves);
        let saver: ConfigSaver = Arc::new(move |_config: &Config, _path: &Path| {
            saves_for_thread.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        });
        let config = isolated_config();
        let mut lifecycle = EngineLifecycle::with_backend(
            config.clone(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );
        assert_eq!(lifecycle.phase(), LifecyclePhase::Stopped);
        let snapshot = lifecycle.snapshot();
        assert_eq!(snapshot.generation, None);
        assert!(snapshot.sessions.is_empty());
        for _ in 0..3 {
            let update = lifecycle.poll();
            assert!(!update.changed);
            assert!(update.events.is_empty());
            assert_eq!(update.snapshot, snapshot);
        }
        assert_eq!(runner_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(saves.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(lifecycle.config().receive_dir, config.receive_dir);
        assert_eq!(lifecycle.config().port, config.port);

        // The public constructor is also inert until the host explicitly starts.
        let public =
            EngineLifecycle::new(config, "C:/hfx-isolated/config.ini", "C:/hfx-isolated/bin");
        assert_eq!(public.phase(), LifecyclePhase::Stopped);
        assert!(public.snapshot().generation.is_none());
    }

    #[test]
    fn explicit_start_uses_config_engine_options_and_rejects_a_second_start() {
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let (runner_gate, release_guard) = gate();
        let gate_for_thread = Arc::clone(&runner_gate);
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
                gate_for_thread.wait();
            },
        );
        let config_path = PathBuf::from("C:/hfx-isolated/config.ini");
        let search_dir = PathBuf::from("C:/hfx-isolated/bin");
        let new_receive = PathBuf::from("C:/hfx-isolated/new-receive");
        let initial = isolated_config();
        let mut lifecycle = EngineLifecycle::with_backend(
            initial.clone(),
            config_path.clone(),
            search_dir.clone(),
            runner,
            saver,
        );
        assert!(saves.entries().is_empty());

        let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let generation = lifecycle
            .start(ConnectMode::Ip(ip), 6123, new_receive.clone())
            .expect("explicit start");
        assert_eq!(generation, 1);
        let probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runner started");
        assert_eq!(probe.options.mode, ConnectMode::Ip(ip));
        assert_eq!(probe.options.port, 6123);
        assert_eq!(probe.options.receive_dir, new_receive);
        assert_eq!(probe.options.device, Some("SERIAL-A".to_string()));
        assert_eq!(probe.options.component, "example.hfx.service/.Receiver");
        assert_eq!(
            probe.options.adb_path,
            Some(PathBuf::from("C:/hfx-isolated/adb.exe"))
        );
        assert_eq!(probe.options.adb_search_dir, search_dir);
        assert_eq!(probe.options.local_port, 6123);
        assert!(!probe.options.pinned);
        assert_eq!(probe.max_devices, 5);
        assert!(!probe.stop.load(Ordering::Relaxed));

        let saved = saves.entries();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].1, config_path);
        assert_eq!(saved[0].0.receive_dir, new_receive);
        assert_eq!(saved[0].0.port, 6123);
        assert_eq!(saved[0].0.max_devices, 5);
        assert_eq!(saved[0].0.device, Some("SERIAL-A".to_string()));
        assert_eq!(saved[0].0.speed_limit_mb, 17);
        assert_eq!(
            saved[0].0.device_speed_limits.get("192.168.1.7:5740"),
            Some(&9)
        );
        assert_eq!(saved[0].0.theme_mode, 2);
        assert!(saved[0].0.use_system_accent);
        assert_eq!(lifecycle.config().receive_dir, new_receive);
        assert_eq!(lifecycle.config().port, 6123);
        assert_eq!(lifecycle.config().sendto, initial.sendto);
        assert_eq!(
            lifecycle.config().service_component,
            initial.service_component
        );
        assert_eq!(lifecycle.config().adb_path, initial.adb_path);
        assert_eq!(lifecycle.config().theme_mode, 2);

        let update = lifecycle.poll();
        assert!(update.changed);
        assert_eq!(
            update.events,
            vec![LifecycleEvent::Started { generation: 1 }]
        );
        assert_eq!(update.snapshot.phase, LifecyclePhase::Running);
        assert_eq!(update.snapshot.generation, Some(1));
        assert!(update.snapshot.sessions.is_empty());
        let quiet = lifecycle.poll();
        assert!(!quiet.changed);
        assert!(quiet.events.is_empty());

        assert!(matches!(
            lifecycle.start(
                ConnectMode::Auto,
                7000,
                PathBuf::from("C:/hfx-isolated/other")
            ),
            Err(StartError::AlreadyRunning { generation: 1 })
        ));
        assert_eq!(lifecycle.config().port, 6123);
        assert_eq!(saves.entries().len(), 1);
        assert!(matches!(
            probe_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));

        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::Requested { generation: 1 }
        );
        assert!(probe.stop.load(Ordering::Relaxed));
        runner_gate.release();
        drop(release_guard);
        let (snapshot, stopped_events) =
            poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        assert_eq!(snapshot.generation, None);
        assert_eq!(
            stopped_events,
            vec![
                LifecycleEvent::StopRequested { generation: 1 },
                LifecycleEvent::Stopped {
                    generation: 1,
                    requested: true,
                    outcome: ReapOutcome::Finished,
                },
            ]
        );
    }

    #[test]
    fn session_updates_preserve_exact_keys_and_stopped_removes_only_its_key() {
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let (runner_gate, release_guard) = gate();
        let gate_for_thread = Arc::clone(&runner_gate);
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
                gate_for_thread.wait();
            },
        );
        let mut lifecycle = EngineLifecycle::with_backend(
            isolated_config(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );
        lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/receive-one"),
            )
            .expect("start");
        let probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runner started");
        let _ = lifecycle.poll();

        (probe.sink)(
            "SERIAL-A",
            EngineState::Waiting("waiting-serial".to_string()),
        );
        (probe.sink)(
            "192.168.1.7:5740",
            EngineState::Connected(vec!["USB".to_string(), "WIFI".to_string()]),
        );
        (probe.sink)(
            "SERIAL-A-2",
            EngineState::Waiting("waiting-other".to_string()),
        );
        let update = lifecycle.poll();
        assert!(update.changed);
        assert_eq!(update.events.len(), 3);
        assert_eq!(update.snapshot.sessions.len(), 3);
        assert_eq!(
            update.snapshot.sessions.get("SERIAL-A"),
            Some(&EngineState::Waiting("waiting-serial".to_string()))
        );
        assert_eq!(
            update.snapshot.sessions.get("192.168.1.7:5740"),
            Some(&EngineState::Connected(vec![
                "USB".to_string(),
                "WIFI".to_string()
            ]))
        );
        assert_eq!(
            update.snapshot.sessions.get("SERIAL-A-2"),
            Some(&EngineState::Waiting("waiting-other".to_string()))
        );

        (probe.sink)(
            "SERIAL-A",
            EngineState::Retrying("retry-serial".to_string()),
        );
        (probe.sink)(
            "192.168.1.7:5740",
            EngineState::Blocked("blocked-remote".to_string()),
        );
        (probe.sink)("SERIAL-A-2", EngineState::Stopped);
        let update = lifecycle.poll();
        assert_eq!(
            update.events,
            vec![
                LifecycleEvent::SessionState {
                    generation: 1,
                    key: "SERIAL-A".to_string(),
                    state: EngineState::Retrying("retry-serial".to_string()),
                },
                LifecycleEvent::SessionState {
                    generation: 1,
                    key: "192.168.1.7:5740".to_string(),
                    state: EngineState::Blocked("blocked-remote".to_string()),
                },
                LifecycleEvent::SessionState {
                    generation: 1,
                    key: "SERIAL-A-2".to_string(),
                    state: EngineState::Stopped,
                },
            ]
        );
        assert_eq!(update.snapshot.sessions.len(), 2);
        assert_eq!(
            update.snapshot.sessions.get("SERIAL-A"),
            Some(&EngineState::Retrying("retry-serial".to_string()))
        );
        assert_eq!(
            update.snapshot.sessions.get("192.168.1.7:5740"),
            Some(&EngineState::Blocked("blocked-remote".to_string()))
        );
        assert!(!update.snapshot.sessions.contains_key("SERIAL-A-2"));

        // The engine also uses the empty string as a real session key.
        (probe.sink)("", EngineState::Waiting("empty-key-preserved".to_string()));
        let update = lifecycle.poll();
        assert_eq!(
            update.snapshot.sessions.get(""),
            Some(&EngineState::Waiting("empty-key-preserved".to_string()))
        );
        (probe.sink)("", EngineState::Stopped);
        let update = lifecycle.poll();
        assert!(!update.snapshot.sessions.contains_key(""));
        assert_eq!(update.snapshot.sessions.len(), 2);

        (probe.sink)("SERIAL-A", EngineState::Stopped);
        let update = lifecycle.poll();
        assert!(!update.snapshot.sessions.contains_key("SERIAL-A"));
        assert!(update.snapshot.sessions.contains_key("192.168.1.7:5740"));

        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::Requested { generation: 1 }
        );
        runner_gate.release();
        drop(release_guard);
        let (snapshot, _) = poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        assert!(snapshot.sessions.is_empty());
    }

    #[test]
    fn request_stop_sets_flag_returns_while_worker_blocks_and_only_poll_after_join_reports_stopped()
    {
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let (runner_gate, release_guard) = gate();
        let gate_for_thread = Arc::clone(&runner_gate);
        let finished = Arc::new(AtomicUsize::new(0));
        let finished_for_thread = Arc::clone(&finished);
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
                gate_for_thread.wait();
                finished_for_thread.fetch_add(1, AtomicOrdering::SeqCst);
            },
        );
        let mut lifecycle = EngineLifecycle::with_backend(
            isolated_config(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );
        lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/receive-stop"),
            )
            .expect("start");
        let probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runner started");
        let _ = lifecycle.poll();
        (probe.sink)("SERIAL-A", EngineState::Connected(vec!["USB".to_string()]));
        let update = lifecycle.poll();
        assert_eq!(update.snapshot.sessions.len(), 1);

        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::Requested { generation: 1 }
        );
        // request_stop returned although the fake worker is still parked at the gate.
        assert_eq!(finished.load(AtomicOrdering::SeqCst), 0);
        assert!(probe.stop.load(Ordering::Relaxed));

        let update = lifecycle.poll();
        assert!(update.changed);
        assert_eq!(
            update.events,
            vec![LifecycleEvent::StopRequested { generation: 1 }]
        );
        assert_eq!(update.snapshot.phase, LifecyclePhase::Stopping);
        assert_eq!(update.snapshot.generation, Some(1));
        assert!(update.snapshot.sessions.is_empty());
        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::AlreadyStopping { generation: 1 }
        );
        assert!(matches!(
            lifecycle.start(
                ConnectMode::Auto,
                7001,
                PathBuf::from("C:/hfx-isolated/receive-new")
            ),
            Err(StartError::AlreadyStopping { generation: 1 })
        ));
        assert_eq!(saves.entries().len(), 1);
        assert!(matches!(
            probe_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let quiet = lifecycle.poll();
        assert!(!quiet.changed);
        assert!(quiet.events.is_empty());
        assert_eq!(quiet.snapshot.phase, LifecyclePhase::Stopping);
        assert_eq!(finished.load(AtomicOrdering::SeqCst), 0);

        runner_gate.release();
        drop(release_guard);
        let (snapshot, stopped_events) =
            poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        assert_eq!(finished.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(snapshot.phase, LifecyclePhase::Stopped);
        assert_eq!(snapshot.generation, None);
        assert!(snapshot.sessions.is_empty());
        assert_eq!(
            stopped_events,
            vec![LifecycleEvent::Stopped {
                generation: 1,
                requested: true,
                outcome: ReapOutcome::Finished,
            }]
        );
        assert_eq!(lifecycle.request_stop(), StopRequestOutcome::NotRunning);
    }

    #[test]
    fn late_events_while_stopping_are_ignored_and_restart_uses_a_new_generation() {
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let (gate_one, release_one) = gate();
        let (gate_two, release_two) = gate();
        let gates = vec![Arc::clone(&gate_one), Arc::clone(&gate_two)];
        let next = Arc::new(AtomicUsize::new(0));
        let next_for_thread = Arc::clone(&next);
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                let index = next_for_thread.fetch_add(1, AtomicOrdering::SeqCst);
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
                if let Some(gate) = gates.get(index) {
                    gate.wait();
                }
            },
        );
        let mut lifecycle = EngineLifecycle::with_backend(
            isolated_config(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );
        let first_dir = PathBuf::from("C:/hfx-isolated/receive-first");
        assert_eq!(
            lifecycle
                .start(ConnectMode::Auto, 5741, first_dir.clone())
                .expect("first start"),
            1
        );
        let first = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first runner");
        let _ = lifecycle.poll();
        (first.sink)("SERIAL-A", EngineState::Connected(vec!["USB".to_string()]));
        let update = lifecycle.poll();
        assert_eq!(update.snapshot.sessions.len(), 1);

        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::Requested { generation: 1 }
        );
        let update = lifecycle.poll();
        assert_eq!(
            update.events,
            vec![LifecycleEvent::StopRequested { generation: 1 }]
        );
        assert!(update.snapshot.sessions.is_empty());

        // The old sink is still callable while the worker drains.
        (first.sink)("SERIAL-A", EngineState::Retrying("late-old".to_string()));
        (first.sink)("SERIAL-B", EngineState::Connected(vec!["LATE".to_string()]));
        (first.sink)("", EngineState::Stopped);
        let update = lifecycle.poll();
        assert!(!update.changed);
        assert!(update.events.is_empty());
        assert_eq!(update.snapshot.phase, LifecyclePhase::Stopping);
        assert!(update.snapshot.sessions.is_empty());

        gate_one.release();
        drop(release_one);
        // Even if the worker already finished, only a poll may publish Stopped.
        assert!(matches!(
            lifecycle.start(
                ConnectMode::Discovery,
                5742,
                PathBuf::from("C:/hfx-isolated/too-early")
            ),
            Err(StartError::AlreadyStopping { generation: 1 })
        ));
        let (snapshot, first_events) =
            poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        assert_eq!(snapshot.generation, None);
        assert_eq!(
            first_events,
            vec![LifecycleEvent::Stopped {
                generation: 1,
                requested: true,
                outcome: ReapOutcome::Finished,
            }]
        );

        (first.sink)(
            "SERIAL-A",
            EngineState::Connected(vec!["STALE".to_string()]),
        );
        let update = lifecycle.poll();
        assert!(!update.changed);
        assert!(update.events.is_empty());
        assert!(update.snapshot.sessions.is_empty());

        let second_dir = PathBuf::from("C:/hfx-isolated/receive-second");
        assert_eq!(
            lifecycle
                .start(ConnectMode::Discovery, 5742, second_dir.clone())
                .expect("second start"),
            2
        );
        let second = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second runner");
        assert_eq!(second.options.mode, ConnectMode::Discovery);
        assert_eq!(second.options.port, 5742);
        assert_eq!(second.options.receive_dir, second_dir);
        assert_eq!(second.options.local_port, 5742);
        let update = lifecycle.poll();
        assert_eq!(
            update.events,
            vec![LifecycleEvent::Started { generation: 2 }]
        );
        assert_eq!(update.snapshot.generation, Some(2));
        let saved = saves.entries();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[1].0.port, 5742);
        assert_eq!(saved[1].0.receive_dir, second_dir);

        (second.sink)(
            "SERIAL-C",
            EngineState::Waiting("second-generation".to_string()),
        );
        let update = lifecycle.poll();
        assert_eq!(update.events.len(), 1);
        assert_eq!(update.snapshot.sessions.len(), 1);
        assert_eq!(
            update.snapshot.sessions.get("SERIAL-C"),
            Some(&EngineState::Waiting("second-generation".to_string()))
        );
        assert!(!update.snapshot.sessions.contains_key("SERIAL-A"));

        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::Requested { generation: 2 }
        );
        gate_two.release();
        drop(release_two);
        let (_, second_events) = poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        let tail: Vec<_> = second_events
            .into_iter()
            .filter(|event| matches!(event, LifecycleEvent::Stopped { .. }))
            .collect();
        assert_eq!(
            tail,
            vec![LifecycleEvent::Stopped {
                generation: 2,
                requested: true,
                outcome: ReapOutcome::Finished,
            }]
        );
    }

    #[test]
    fn natural_worker_exit_is_joined_and_reported_without_a_stop_request() {
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                (sink)(
                    "192.168.1.9:5740",
                    EngineState::Connected(vec!["LAN".to_string()]),
                );
                (sink)("192.168.1.9:5740", EngineState::Stopped);
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
            },
        );
        let mut lifecycle = EngineLifecycle::with_backend(
            isolated_config(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );
        let generation = lifecycle
            .start(
                ConnectMode::Discovery,
                5740,
                PathBuf::from("C:/hfx-isolated/receive-natural"),
            )
            .expect("start");
        assert_eq!(generation, 1);
        let probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runner invoked");
        assert!(!probe.stop.load(Ordering::Relaxed));
        assert!(!probe.options.pinned);

        let (snapshot, events) = poll_until(&mut lifecycle, |snapshot, events| {
            snapshot.is_stopped()
                && events
                    .iter()
                    .any(|event| matches!(event, LifecycleEvent::Stopped { .. }))
        });
        assert_eq!(snapshot.phase, LifecyclePhase::Stopped);
        assert_eq!(snapshot.generation, None);
        assert!(snapshot.sessions.is_empty());
        assert_eq!(
            events,
            vec![
                LifecycleEvent::Started { generation: 1 },
                LifecycleEvent::SessionState {
                    generation: 1,
                    key: "192.168.1.9:5740".to_string(),
                    state: EngineState::Connected(vec!["LAN".to_string()]),
                },
                LifecycleEvent::SessionState {
                    generation: 1,
                    key: "192.168.1.9:5740".to_string(),
                    state: EngineState::Stopped,
                },
                LifecycleEvent::Stopped {
                    generation: 1,
                    requested: false,
                    outcome: ReapOutcome::Finished,
                },
            ]
        );
        assert_eq!(lifecycle.request_stop(), StopRequestOutcome::NotRunning);
    }

    #[test]
    fn rejected_isolated_save_does_not_spawn_or_publish_start_draft() {
        let calls = Arc::new(AtomicUsize::new(0));
        let save_calls = Arc::clone(&calls);
        let saver: ConfigSaver = Arc::new(move |config: &Config, _path: &Path| {
            assert_eq!(config.port, 6200);
            assert_eq!(config.receive_dir, Path::new("C:/hfx-isolated/draft"));
            save_calls.fetch_add(1, AtomicOrdering::SeqCst);
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "isolated config is read-only",
            ))
        });
        let runs = Arc::new(AtomicUsize::new(0));
        let worker_calls = Arc::clone(&runs);
        let runner: Runner = Arc::new(move |_, _, _, _| {
            worker_calls.fetch_add(1, AtomicOrdering::SeqCst);
        });
        let original = isolated_config();
        let mut lifecycle = EngineLifecycle::with_backend(
            original.clone(),
            PathBuf::from("C:/hfx-isolated/read-only.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );
        assert!(matches!(
            lifecycle.start_after_save(ConnectMode::Auto, 6200, PathBuf::from("C:/hfx-isolated/draft"), |_| panic!("preparation must not run after a rejected save")),
            Err(StartError::ConfigSaveFailed(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(runs.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(lifecycle.config().port, original.port);
        assert_eq!(lifecycle.config().receive_dir, original.receive_dir);
        assert_eq!(lifecycle.next_generation, 0);
        let update = lifecycle.poll();
        assert!(!update.changed);
        assert!(update.events.is_empty());
        assert!(update.snapshot.is_stopped());
        assert_eq!(update.snapshot.generation, None);
        assert_eq!(lifecycle.request_stop(), StopRequestOutcome::NotRunning);
    }

    #[test]
    fn dropping_a_running_lifecycle_signals_stop_and_joins_the_worker() {
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let finished = Arc::new(AtomicUsize::new(0));
        let finished_for_thread = Arc::clone(&finished);
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                let stop_for_test = Arc::clone(&stop);
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
                while !stop_for_test.load(Ordering::Relaxed) {
                    thread::yield_now();
                }
                finished_for_thread.fetch_add(1, AtomicOrdering::SeqCst);
            },
        );
        let mut lifecycle = EngineLifecycle::with_backend(
            isolated_config(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );
        lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/receive-drop"),
            )
            .expect("start");
        let probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runner started");
        assert!(!probe.stop.load(Ordering::Relaxed));
        assert_eq!(finished.load(AtomicOrdering::SeqCst), 0);
        drop(lifecycle);
        assert_eq!(finished.load(AtomicOrdering::SeqCst), 1);
        assert!(probe.stop.load(Ordering::Relaxed));
    }

    #[test]
    fn real_generation_injects_fresh_publishers_drains_while_running_and_closes_after_stop() {
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                let stop_for_test = Arc::clone(&stop);
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
                while !stop_for_test.load(Ordering::Relaxed) {
                    thread::yield_now();
                }
            },
        );
        let mut lifecycle = EngineLifecycle::with_backend(
            isolated_config(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );

        let first_generation = lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/receipts-one"),
            )
            .expect("first generation starts");
        let first_probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first runner received options");
        let first_publisher = first_probe
            .options
            .receive_observer
            .clone()
            .expect("production runner options carry the real generation publisher");

        let first_tick = lifecycle.poll();
        assert_eq!(first_tick.snapshot.phase, LifecyclePhase::Running);
        assert_eq!(first_tick.snapshot.generation, Some(first_generation));
        let empty = first_tick
            .receipt_batch
            .expect("Running generation exposes its subscription drain");
        assert_eq!(empty.generation, first_generation);
        assert!(!empty.loss);
        assert!(
            empty.events.is_empty(),
            "an idle drain is not stream end or success"
        );

        let first_receipt = first_publisher
            .begin("USB-REAL-KEY")
            .expect("running real publisher accepts a start");
        first_receipt.finish(hfx_receiver::receive_terminal::Outcome::Completed);
        let completed_tick = lifecycle.poll();
        let completed = completed_tick
            .receipt_batch
            .expect("Running generation delivers its drained batch");
        assert_eq!(completed.generation, first_generation);
        assert!(!completed.loss);
        assert_eq!(completed.events.len(), 2);
        assert_eq!(completed.events[0].device, "USB-REAL-KEY");
        assert_eq!(completed.events[0].generation, first_generation);
        assert!(matches!(
            completed.events[0].kind,
            receive_terminal::Kind::Started
        ));
        assert_eq!(completed.events[1].device, "USB-REAL-KEY");
        assert!(matches!(
            completed.events[1].kind,
            receive_terminal::Kind::Finished(hfx_receiver::receive_terminal::Outcome::Completed)
        ));

        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::Requested {
                generation: first_generation
            }
        );
        // Even an explicit Completed queued while the worker is draining is not
        // exposed as a live batch once the lifecycle is Stopping.
        let late = first_publisher
            .begin("LATE-STOPPING-KEY")
            .expect("subscription still exists before Joined is polled");
        late.finish(hfx_receiver::receive_terminal::Outcome::Completed);
        let stopping = lifecycle.poll();
        assert!(matches!(
            stopping.snapshot.phase,
            LifecyclePhase::Stopping | LifecyclePhase::Stopped
        ));
        assert!(stopping.receipt_batch.is_none());
        poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        assert!(
            first_publisher.begin("AFTER-RETIRE").is_none(),
            "retiring ActiveRun closes the old generation publisher"
        );

        let second_generation = lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/receipts-two"),
            )
            .expect("second generation starts after join");
        assert_ne!(second_generation, first_generation);
        let second_probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second runner received options");
        let second_publisher = second_probe
            .options
            .receive_observer
            .clone()
            .expect("second generation has its own publisher");
        assert!(
            first_publisher.begin("OLD-GENERATION").is_none(),
            "old publisher can never enqueue into the new generation"
        );
        let second_receipt = second_publisher
            .begin("LAN-REAL-KEY")
            .expect("fresh channel accepts from operation one");
        second_receipt.finish(hfx_receiver::receive_terminal::Outcome::LocalFailure);
        let second_tick = lifecycle.poll();
        let second_batch = second_tick
            .receipt_batch
            .expect("second Running generation drains its own batch");
        assert_eq!(second_batch.generation, second_generation);
        assert!(!second_batch.loss);
        assert_eq!(second_batch.events.len(), 2);
        assert!(second_batch
            .events
            .iter()
            .all(|event| event.generation == second_generation));
        assert!(second_batch
            .events
            .iter()
            .all(|event| event.device == "LAN-REAL-KEY"));
        assert_eq!(second_batch.events[0].sequence, 1);
        assert_eq!(second_batch.events[0].operation, 1);
        assert!(matches!(
            second_batch.events[1].kind,
            receive_terminal::Kind::Finished(hfx_receiver::receive_terminal::Outcome::LocalFailure)
        ));
        let _ = lifecycle.request_stop();
        poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        assert!(lifecycle.poll().receipt_batch.is_none());
    }

    #[test]
    fn send_receipt_generation_rotates_independently_from_receive_and_drains_only_while_running() {
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                let stop_for_test = Arc::clone(&stop);
                // Each generation hands its options out once, then idles until stop.
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
                while !stop_for_test.load(Ordering::Relaxed) {
                    thread::yield_now();
                }
            },
        );
        let mut lifecycle = EngineLifecycle::with_backend(
            isolated_config(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );

        let first_generation = lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/send-receipts-one"),
            )
            .expect("first generation starts");
        let first_probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first runner received options");
        assert!(
            first_probe.options.receive_observer.is_some(),
            "the same generation still injects its receive publisher"
        );
        let first_send_publisher = first_probe
            .options
            .send_observer
            .clone()
            .expect("production runner options carry the real generation send publisher");
        let first_receive_publisher = first_probe
            .options
            .receive_observer
            .clone()
            .expect("receive publisher is present and independent");
        let rendered = format!("{:?}", first_probe.options);
        assert!(rendered.contains("<send-terminal-publisher>"));
        assert!(rendered.contains("<receive-terminal-publisher>"));

        let idle = lifecycle.poll();
        assert_eq!(idle.snapshot.phase, LifecyclePhase::Running);
        assert_eq!(idle.snapshot.generation, Some(first_generation));
        let idle_send = idle
            .send_batch
            .expect("Running generation exposes its send subscription drain");
        assert_eq!(idle_send.generation, first_generation);
        assert!(!idle_send.loss);
        assert!(
            idle_send.events.is_empty(),
            "idle send drain is not success"
        );
        assert!(idle
            .receipt_batch
            .expect("receive subscription is still drained")
            .events
            .is_empty());

        // Receive evidence must never leak into the send channel.
        let received = first_receive_publisher
            .begin("RECEIVE-ONLY-KEY")
            .expect("running receive publisher accepts");
        received.finish(hfx_receiver::receive_terminal::Outcome::Completed);
        let send_only = first_send_publisher
            .begin("SEND-REAL-KEY")
            .expect("running send publisher accepts");
        send_only.finish(send_terminal::Outcome::PeerRejected);
        let mixed = lifecycle.poll();
        let send_seen = mixed.send_batch.expect("Running send drain");
        assert_eq!(send_seen.generation, first_generation);
        assert!(!send_seen.loss);
        assert_eq!(send_seen.events.len(), 2);
        assert_eq!(send_seen.events[0].device, "SEND-REAL-KEY");
        assert_eq!(send_seen.events[0].sequence, 1);
        assert_eq!(send_seen.events[0].operation, 1);
        assert!(matches!(
            send_seen.events[0].kind,
            send_terminal::Kind::Started
        ));
        assert_eq!(send_seen.events[1].device, "SEND-REAL-KEY");
        assert_eq!(send_seen.events[1].sequence, 2);
        assert_eq!(send_seen.events[1].operation, 1);
        assert!(matches!(
            send_seen.events[1].kind,
            send_terminal::Kind::Finished(send_terminal::Outcome::PeerRejected)
        ));
        let receive_seen = mixed.receipt_batch.expect("Running receive drain");
        assert_eq!(receive_seen.generation, first_generation);
        assert!(!receive_seen.loss);
        assert_eq!(receive_seen.events.len(), 2);
        assert!(receive_seen
            .events
            .iter()
            .all(|event| event.device == "RECEIVE-ONLY-KEY"));
        assert!(send_seen
            .events
            .iter()
            .all(|event| event.device != "RECEIVE-ONLY-KEY"));

        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::Requested {
                generation: first_generation
            }
        );
        // An explicit Verified queued while the worker is draining must not be
        // exposed once the lifecycle is Stopping.
        let late = first_send_publisher
            .begin("LATE-SEND-KEY")
            .expect("subscription still exists before Joined is polled");
        late.finish(send_terminal::Outcome::Verified);
        let stopping = lifecycle.poll();
        assert!(matches!(
            stopping.snapshot.phase,
            LifecyclePhase::Stopping | LifecyclePhase::Stopped
        ));
        assert!(stopping.send_batch.is_none());
        assert!(stopping.receipt_batch.is_none());
        poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        assert!(
            first_send_publisher.begin("AFTER-RETIRE").is_none(),
            "retiring ActiveRun closes the old generation send publisher"
        );
        assert!(first_receive_publisher.begin("AFTER-RETIRE").is_none());

        let second_generation = lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/send-receipts-two"),
            )
            .expect("second generation starts after join");
        assert_ne!(second_generation, first_generation);
        let second_probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second runner received options");
        let second_send_publisher = second_probe
            .options
            .send_observer
            .clone()
            .expect("second generation has its own send publisher");
        assert!(
            first_send_publisher.begin("OLD-GENERATION").is_none(),
            "old send publisher can never enqueue into the new generation"
        );
        let fresh = second_send_publisher
            .begin("LAN-SEND-KEY")
            .expect("fresh send channel accepts from operation one");
        fresh.finish(send_terminal::Outcome::Verified);
        let second_tick = lifecycle.poll();
        let second_send = second_tick
            .send_batch
            .expect("second Running generation drains its own send batch");
        assert_eq!(second_send.generation, second_generation);
        assert!(!second_send.loss);
        assert_eq!(second_send.events.len(), 2);
        assert!(second_send
            .events
            .iter()
            .all(|event| event.generation == second_generation));
        assert!(second_send
            .events
            .iter()
            .all(|event| event.device == "LAN-SEND-KEY"));
        assert_eq!(second_send.events[0].sequence, 1);
        assert_eq!(second_send.events[0].operation, 1);
        assert!(matches!(
            second_send.events[1].kind,
            send_terminal::Kind::Finished(send_terminal::Outcome::Verified)
        ));
        // The fresh receive channel of generation two did not receive the send event.
        let second_receive = second_tick
            .receipt_batch
            .expect("second Running generation still drains receive separately");
        assert_eq!(second_receive.generation, second_generation);
        assert!(second_receive.events.is_empty());
        let _ = lifecycle.request_stop();
        poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        let final_tick = lifecycle.poll();
        assert!(final_tick.send_batch.is_none());
        assert!(final_tick.receipt_batch.is_none());
    }

    #[test]
    fn send_progress_generation_binds_one_subscription_drains_only_running_and_retires_with_generation(
    ) {
        use hfx_receiver::send_progress::{EventKind, RoundPlan};
        let saves = SaveLog::default();
        let saver = saves.ok_saver();
        let (probe_tx, probe_rx) = mpsc::channel::<Probe>();
        let runner: Runner = Arc::new(
            move |options: EngineOptions,
                  stop: Arc<AtomicBool>,
                  max_devices: usize,
                  sink: MultiStateSink| {
                let stop_for_test = Arc::clone(&stop);
                let _ = probe_tx.send(Probe {
                    options,
                    stop,
                    max_devices,
                    sink,
                });
                while !stop_for_test.load(Ordering::Relaxed) {
                    thread::yield_now();
                }
            },
        );
        let mut lifecycle = EngineLifecycle::with_backend(
            isolated_config(),
            PathBuf::from("C:/hfx-isolated/config.ini"),
            PathBuf::from("C:/hfx-isolated/bin"),
            runner,
            saver,
        );
        let first_generation = lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/progress-one"),
            )
            .expect("first generation starts");
        let first_probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first runner options");
        assert!(first_probe.options.send_progress_observer.is_some());
        assert!(format!("{:?}", first_probe.options).contains("<send-progress-publisher>"));
        let first_publisher = first_probe
            .options
            .send_progress_observer
            .clone()
            .expect("real per-generation progress publisher");
        let idle = lifecycle.poll();
        let empty = idle
            .send_progress_batch
            .expect("Running generation exposes progress drain");
        assert_eq!(empty.generation, first_generation);
        assert!(!empty.loss);
        assert!(empty.events.is_empty());
        assert!(idle
            .send_batch
            .expect("send receipts still drained")
            .events
            .is_empty());

        let plan = RoundPlan {
            planned_files: 1,
            planned_bytes: 100,
            resumed_bytes: 20,
            channels: vec!["USB_ADB".to_owned(), "wlan0".to_owned()],
            source_paths: Vec::new(),
        };
        let guard = first_publisher
            .begin_round(1, "USB-PROGRESS-KEY", plan.clone())
            .expect("running channel accepts a real round id");
        let reporter = guard.reporter();
        reporter.record_written(0, "/phone/a.bin", 100, 50);
        let running_tick = lifecycle.poll();
        let seen = running_tick
            .send_progress_batch
            .expect("Running drains progress telemetry");
        assert_eq!(seen.generation, first_generation);
        assert!(!seen.loss);
        assert_eq!(seen.events.len(), 2);
        assert!(matches!(&seen.events[0].kind, EventKind::Started(p) if p == &plan));
        let EventKind::Progress(sample) = &seen.events[1].kind else {
            panic!("expected progress");
        };
        assert_eq!(sample.written_bytes, 50);
        assert_eq!(sample.channels[0].written_bytes, 50);
        assert!(running_tick
            .send_batch
            .expect("receipt channel separate")
            .events
            .is_empty());
        drop(guard);
        let stopped_tick = lifecycle.poll();
        let stopped = stopped_tick.send_progress_batch.expect("Running drain");
        assert_eq!(stopped.events.len(), 1);
        assert_eq!(stopped.events[0].kind, EventKind::Stopped);
        assert_eq!(stopped.events[0].round_id, 1);
        assert_eq!(stopped.events[0].device, "USB-PROGRESS-KEY");

        // Open another telemetry round, then stop: Stopping never exposes it,
        // retirement closes the publisher and late reporter writes are ignored.
        let late_guard = first_publisher
            .begin_round(
                2,
                "USB-PROGRESS-KEY",
                RoundPlan {
                    planned_files: 1,
                    planned_bytes: 10,
                    resumed_bytes: 0,
                    channels: vec!["USB_ADB".to_owned()],
                    source_paths: Vec::new(),
                },
            )
            .expect("second round still running");
        let late_reporter = late_guard.reporter();
        assert_eq!(
            lifecycle.request_stop(),
            StopRequestOutcome::Requested {
                generation: first_generation
            }
        );
        let stopping = lifecycle.poll();
        assert!(stopping.send_progress_batch.is_none());
        poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        late_reporter.record_written(0, "/phone/late.bin", 10, 10);
        drop(late_guard);
        assert!(
            first_publisher
                .begin_round(
                    3,
                    "USB-PROGRESS-KEY",
                    RoundPlan {
                        planned_files: 1,
                        planned_bytes: 10,
                        resumed_bytes: 0,
                        channels: vec!["USB_ADB".to_owned()],
                        source_paths: Vec::new(),
                    },
                )
                .is_none(),
            "retiring ActiveRun closes the generation progress publisher"
        );
        assert!(lifecycle.poll().send_progress_batch.is_none());

        let second_generation = lifecycle
            .start(
                ConnectMode::Auto,
                5740,
                PathBuf::from("C:/hfx-isolated/progress-two"),
            )
            .expect("second generation starts");
        assert_ne!(second_generation, first_generation);
        let second_probe = probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second runner options");
        let second_publisher = second_probe
            .options
            .send_progress_observer
            .clone()
            .expect("fresh progress publisher");
        let second_guard = second_publisher
            .begin_round(
                1,
                "LAN-PROGRESS-KEY",
                RoundPlan {
                    planned_files: 1,
                    planned_bytes: 5,
                    resumed_bytes: 0,
                    channels: vec!["wlan0".to_owned()],
                    source_paths: Vec::new(),
                },
            )
            .expect("fresh generation accepts from sequence one");
        second_guard
            .reporter()
            .record_written(0, "/phone/b.bin", 5, 5);
        drop(second_guard);
        let second_seen = lifecycle
            .poll()
            .send_progress_batch
            .expect("second Running drain");
        assert_eq!(second_seen.generation, second_generation);
        assert!(!second_seen.loss);
        assert_eq!(second_seen.events.len(), 3);
        assert!(second_seen
            .events
            .iter()
            .all(|event| event.generation == second_generation));
        assert!(second_seen
            .events
            .iter()
            .all(|event| event.device == "LAN-PROGRESS-KEY"));
        assert_eq!(second_seen.events[0].sequence, 1);
        assert_eq!(second_seen.events[2].kind, EventKind::Stopped);
        let _ = lifecycle.request_stop();
        poll_until(&mut lifecycle, |snapshot, _| snapshot.is_stopped());
        assert!(lifecycle.poll().send_progress_batch.is_none());
    }
}
