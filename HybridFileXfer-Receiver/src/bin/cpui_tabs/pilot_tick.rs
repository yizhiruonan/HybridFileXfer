//! Coalesced application refresh while the isolated receiver is active.
//! A window-local repaint is not enough when the main window is minimized.
//! The cadence can be raised (live receive panels) or lowered (idle/tray)
//! while the same worker keeps at most one wake outstanding until the host
//! acknowledges it in `App::update`.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use cpui::Waker;

#[derive(Clone, Copy)]
struct State {
    stopped: bool,
    interval: Duration,
}

struct Signal {
    state: Mutex<State>,
    ready: Condvar,
    pending: AtomicBool,
}

pub(super) struct Tick(Arc<Signal>);

impl Tick {
    pub(super) fn start(interval: Duration, waker: Waker) -> io::Result<Self> {
        let signal = Arc::new(Signal {
            state: Mutex::new(State {
                stopped: false,
                interval: interval.max(Duration::from_millis(1)),
            }),
            ready: Condvar::new(),
            pending: AtomicBool::new(false),
        });
        let worker = Arc::clone(&signal);
        thread::Builder::new()
            .name("hfx-cpui-live-tick".into())
            .spawn(move || loop {
                let state = worker
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if state.stopped {
                    return;
                }
                let interval = state.interval;
                let (state, elapsed) = worker
                    .ready
                    .wait_timeout(state, interval)
                    .unwrap_or_else(|poison| poison.into_inner());
                if state.stopped {
                    return;
                }
                if !elapsed.timed_out() {
                    // A cadence change notified the condvar: start a fresh wait
                    // with the interval the host just installed.
                    continue;
                }
                let notify = !worker.pending.swap(true, Ordering::AcqRel);
                drop(state);
                if notify {
                    waker.wake();
                }
            })?;
        Ok(Self(signal))
    }

    /// Changes the period used by subsequent waits. Notifying wakes the
    /// sleeping worker early so a shorter period takes effect immediately and
    /// a longer period does not inherit the remainder of an old short wait.
    pub(super) fn set_interval(&self, interval: Duration) {
        let interval = interval.max(Duration::from_millis(1));
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.interval == interval {
            return;
        }
        state.interval = interval;
        drop(state);
        self.0.ready.notify_all();
    }

    pub(super) fn acknowledge(&self) {
        self.0.pending.store(false, Ordering::Release);
    }
}

impl Drop for Tick {
    fn drop(&mut self) {
        // A queued final wake is harmless; never wait in the UI for a running
        // wake callback. The worker leaves promptly after the flag is visible.
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.stopped = true;
        self.0.ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn outstanding_wakes_are_coalesced_until_the_host_consumes_one() {
        let (tx, rx) = mpsc::channel();
        let callback = Waker::new(move || {
            let _ = tx.send(());
        });
        let tick = Tick::start(Duration::from_millis(1), callback).unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(16)).is_err());
        tick.acknowledge();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
    }

    #[test]
    fn dropping_before_the_first_deadline_interrupts_the_worker() {
        let (tx, rx) = mpsc::channel();
        let callback = Waker::new(move || {
            let _ = tx.send(());
        });
        let tick = Tick::start(Duration::from_secs(30), callback).unwrap();
        drop(tick);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn raising_the_cadence_wakes_a_worker_sleeping_on_a_long_period() {
        let (tx, rx) = mpsc::channel();
        let callback = Waker::new(move || {
            let _ = tx.send(());
        });
        let tick = Tick::start(Duration::from_secs(30), callback).unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(40)).is_err(),
            "a 30s cadence must not wake early"
        );
        tick.set_interval(Duration::from_millis(1));
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(16)).is_err(),
            "the woken tick stays pending until the host acknowledges it"
        );
        tick.acknowledge();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
    }

    #[test]
    fn lowering_then_raising_the_cadence_rearms_the_same_worker() {
        let (tx, rx) = mpsc::channel();
        let callback = Waker::new(move || {
            let _ = tx.send(());
        });
        let tick = Tick::start(Duration::from_millis(1), callback).unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        // One wake is outstanding now. Lower the cadence first, then release
        // the pending wake: no fast wake may arrive afterwards.
        tick.set_interval(Duration::from_secs(30));
        tick.acknowledge();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(120)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "the worker must wait for the new long period, not the old 1ms one"
        );
        // Returning to a live cadence must rearm the same worker promptly.
        tick.set_interval(Duration::from_millis(1));
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        tick.acknowledge();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
    }
}
